//! Thumbnail pipeline: decode strategy per format, bounded worker pools, generation-based
//! cancellation, in-flight dedupe, a byte-bounded memory LRU and a persistent disk cache.
//!
//! Flow for [`ThumbnailService::request`]:
//! 1. memory LRU (synchronous, only when the caller supplies mtime + size) →
//! 2. dedupe against in-flight requests →
//! 3. queued on the `image` or `video` [`WorkerPool`] with the caller's priority →
//! 4. worker: memory → disk cache → decode (with IDCT scaling for JPEG/RAW) → SIMD resize →
//!    orientation → deliver a [`ThumbResult`] on the results channel → async disk cache write.
//!
//! Stale work: every request carries a `generation`. A request with a newer generation
//! (or [`ThumbnailService::cancel_stale`]) clears queued work, cancels the shared
//! [`CancelToken`] of the old generation (killing running ffmpeg children) and drops their
//! results. Cancelled requests produce no result.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, unbounded};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use forge_core::model::{MediaKind, ext_of, is_visual_preview_ext, media_kind_for_ext};
use forge_core::netpath::is_network_path;
use forge_core::netpolicy::NETWORK_THUMB_WORKERS;
use forge_jobs::{CancelToken, Priority, WorkerPool};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbaImage};
use lru::LruCache;
use parking_lot::Mutex;

use crate::bin_util::{self, parse_jpeg_header};
use crate::doc_preview;
use crate::error::{MediaError, Result};
use crate::html_preview;
use crate::image_meta::{self, ImageFormat, detect_format};
use crate::jpeg_dc;
use crate::pdf_preview;
use crate::raw_preview::{self, PreviewPick};
use crate::turbojpeg_dl;
use crate::video::FfTools;

/// Decoded thumbnail: tightly packed RGBA8, orientation already applied.
#[derive(Clone, PartialEq, Eq)]
pub struct ThumbImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for ThumbImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ThumbImage({}x{})", self.width, self.height)
    }
}

impl ThumbImage {
    pub fn from_rgba(img: RgbaImage) -> Self {
        Self {
            width: img.width(),
            height: img.height(),
            rgba: img.into_raw(),
        }
    }
    pub fn byte_size(&self) -> usize {
        self.rgba.len() + std::mem::size_of::<Self>()
    }
    pub fn to_rgba_image(&self) -> Option<RgbaImage> {
        RgbaImage::from_raw(self.width, self.height, self.rgba.clone())
    }
}

/// Decoder safety limits (decompression-bomb defence).
#[derive(Debug, Clone, Copy)]
pub struct DecodeLimits {
    /// Maximum declared width × height of any decoded input.
    pub max_input_pixels: u64,
    /// Passed to `image::Limits::max_alloc`.
    pub max_alloc_bytes: u64,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_input_pixels: 200_000_000,
            max_alloc_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThumbConfig {
    /// Persistent cache directory (created lazily on write). `None` = memory only.
    pub cache_dir: Option<PathBuf>,
    /// Memory LRU budget in bytes.
    pub memory_budget_bytes: usize,
    /// Workers for image thumbnails of local files. Thumbnails of files on network locations
    /// (images and videos) share one pool of at most
    /// `forge_core::netpolicy::NETWORK_THUMB_WORKERS` workers.
    pub image_threads: usize,
    pub video_threads: usize,
    pub queue_capacity: usize,
    pub limits: DecodeLimits,
    /// JPEG quality for the disk cache.
    pub jpeg_quality: u8,
    /// Pre-discovered FFmpeg tools. When `None`, discovery is deferred until the first video
    /// thumbnail or [`ThumbnailService::ff_tools`] call, checking [`Self::ffmpeg_dir`] then PATH.
    pub ff_tools: Option<FfTools>,
    /// Optional configured FFmpeg directory used by deferred discovery when `ff_tools` is `None`.
    pub ffmpeg_dir: Option<PathBuf>,
    /// Frames sampled to choose a representative video frame.
    pub video_samples: usize,
}

impl Default for ThumbConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self {
            cache_dir: None,
            memory_budget_bytes: 256 * 1024 * 1024,
            image_threads: (cores * 3 / 4).clamp(2, 12),
            video_threads: 2,
            queue_capacity: 512,
            limits: DecodeLimits::default(),
            jpeg_quality: 85,
            ff_tools: None,
            ffmpeg_dir: None,
            video_samples: 5,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThumbRequest {
    pub path: PathBuf,
    /// Long edge in pixels (thumbnails are never upscaled).
    pub size: u32,
    pub priority: Priority,
    pub generation: u64,
    /// Supply the file's mtime and size (from the directory listing) to enable synchronous
    /// memory-cache hits and avoid a `stat` on the worker.
    pub modified: Option<SystemTime>,
    pub file_size: Option<u64>,
}

impl ThumbRequest {
    pub fn new(path: impl Into<PathBuf>, size: u32) -> Self {
        Self {
            path: path.into(),
            size,
            priority: Priority::Normal,
            generation: 0,
            modified: None,
            file_size: None,
        }
    }
    pub fn priority(mut self, p: Priority) -> Self {
        self.priority = p;
        self
    }
    pub fn generation(mut self, g: u64) -> Self {
        self.generation = g;
        self
    }
    pub fn stat(mut self, modified: Option<SystemTime>, size: u64) -> Self {
        self.modified = modified;
        self.file_size = Some(size);
        self
    }
}

#[derive(Debug)]
pub struct ThumbResult {
    pub path: PathBuf,
    pub size: u32,
    pub generation: u64,
    pub image: Result<Arc<ThumbImage>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestStatus {
    /// Served synchronously from memory; no result will be sent.
    MemoryHit(Arc<ThumbImage>),
    Queued,
    /// The same thumbnail is already queued/running; one result will be sent.
    AlreadyInFlight,
    /// The request's generation is older than the current one; ignored.
    Stale,
    /// Queue full of higher-priority work; retry later.
    QueueFull,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThumbStats {
    pub memory_hits: u64,
    pub disk_hits: u64,
    pub generated: u64,
    pub errors: u64,
    pub cancelled: u64,
    pub memory_bytes: usize,
    pub memory_entries: usize,
}

pub type CacheKey = [u8; 32];

/// Cache key = BLAKE3(lowercased path, file size, mtime, thumbnail size).
pub fn cache_key(path: &Path, file_size: u64, modified: Option<SystemTime>, size: u32) -> CacheKey {
    let mut h = blake3::Hasher::new();
    h.update(path.to_string_lossy().to_lowercase().as_bytes());
    h.update(&[0]);
    h.update(&file_size.to_le_bytes());
    let mt: i128 = match modified {
        Some(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        },
        None => i128::MIN,
    };
    h.update(&mt.to_le_bytes());
    h.update(&size.to_le_bytes());
    *h.finalize().as_bytes()
}

struct MemCache {
    lru: LruCache<CacheKey, Arc<ThumbImage>>,
    bytes: usize,
    budget: usize,
}

impl MemCache {
    fn get(&mut self, k: &CacheKey) -> Option<Arc<ThumbImage>> {
        self.lru.get(k).cloned()
    }
    fn insert(&mut self, k: CacheKey, v: Arc<ThumbImage>) {
        let sz = v.byte_size();
        if sz > self.budget {
            return;
        }
        if let Some(old) = self.lru.put(k, v) {
            self.bytes -= old.byte_size();
        }
        self.bytes += sz;
        while self.bytes > self.budget {
            match self.lru.pop_lru() {
                Some((_, old)) => self.bytes -= old.byte_size(),
                None => break,
            }
        }
    }
}

struct GenState {
    current: u64,
    token: CancelToken,
}

struct Inner {
    cfg: ThumbConfig,
    ff: OnceLock<FfTools>,
    tx: Sender<ThumbResult>,
    shard_dirs: [AtomicBool; 256],
    mem: Mutex<MemCache>,
    inflight: Mutex<HashMap<(PathBuf, u32), u64>>,
    gen_state: Mutex<GenState>,
    memory_hits: AtomicU64,
    disk_hits: AtomicU64,
    generated: AtomicU64,
    errors: AtomicU64,
    cancelled: AtomicU64,
}

/// Removes the in-flight entry when a task finishes *or is dropped unrun* (evicted from a
/// full queue or cleared on navigation).
struct InflightGuard {
    inner: Arc<Inner>,
    key: (PathBuf, u32),
    generation: u64,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut m = self.inner.inflight.lock();
        if m.get(&self.key) == Some(&self.generation) {
            m.remove(&self.key);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pool {
    Image,
    Video,
    Doc,
    Network,
}

/// Which pool a thumbnail job runs on. Every job for a file on a network location shares
/// the one network pool, so a mixed folder on a NAS never has more than
/// `NETWORK_THUMB_WORKERS` reads in flight. Local visual documents (PDF, HTML, Office,
/// SVG, EPUB, APK) run on a dedicated bounded pool so they never starve fast photo bursts.
fn pool_for(is_video: bool, is_doc: bool, network: bool) -> Pool {
    match (network, is_video, is_doc) {
        (true, _, _) => Pool::Network,
        (false, true, _) => Pool::Video,
        (false, false, true) => Pool::Doc,
        (false, false, false) => Pool::Image,
    }
}

pub struct ThumbnailService {
    inner: Arc<Inner>,
    rx: Receiver<ThumbResult>,
    image_pool: WorkerPool,
    /// Dedicated bounded pool for PDF/HTML/SVG/Office/EPUB/APK renders so heavy document
    /// rendering does not starve photo/JPEG thumbnail bursts.
    doc_pool: WorkerPool,
    /// Image and video thumbnails of files on network locations (see `forge_core::netpolicy`).
    network_pool: WorkerPool,
    video_pool: WorkerPool,
}

impl ThumbnailService {
    pub fn new(cfg: ThumbConfig) -> Self {
        let (tx, rx) = unbounded();
        let ff = OnceLock::new();
        if let Some(tools) = cfg.ff_tools.clone() {
            let _ = ff.set(tools);
        }
        let image_pool = WorkerPool::new("thumb-image", cfg.image_threads, cfg.queue_capacity);
        let doc_pool = WorkerPool::new(
            "thumb-doc",
            (cfg.image_threads / 2).clamp(1, 4),
            cfg.queue_capacity,
        );
        let network_pool = WorkerPool::new(
            "thumb-network",
            NETWORK_THUMB_WORKERS.min(cfg.image_threads),
            cfg.queue_capacity,
        );
        let video_pool = WorkerPool::new(
            "thumb-video",
            cfg.video_threads,
            (cfg.queue_capacity / 4).max(16),
        );
        let inner = Arc::new(Inner {
            mem: Mutex::new(MemCache {
                lru: LruCache::unbounded(),
                bytes: 0,
                budget: cfg.memory_budget_bytes,
            }),
            ff,
            cfg,
            tx,
            shard_dirs: std::array::from_fn(|_| AtomicBool::new(false)),
            inflight: Mutex::new(HashMap::new()),
            gen_state: Mutex::new(GenState {
                current: 0,
                token: CancelToken::new(),
            }),
            memory_hits: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            generated: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
        });
        Self {
            inner,
            rx,
            image_pool,
            doc_pool,
            network_pool,
            video_pool,
        }
    }

    /// Results channel (cloneable receiver).
    pub fn results(&self) -> &Receiver<ThumbResult> {
        &self.rx
    }

    pub fn current_generation(&self) -> u64 {
        self.inner.gen_state.lock().current
    }

    /// Makes `generation` current: drops all queued work, discards unread stale results still
    /// sitting in the results channel, cancels running work of older generations and forgets
    /// their in-flight entries. No-op if not newer.
    pub fn cancel_stale(&self, generation: u64) {
        let mut drained = 0u64;
        {
            let mut g = self.inner.gen_state.lock();
            if generation <= g.current {
                return;
            }
            g.current = generation;
            g.token.cancel();
            g.token = CancelToken::new();
            // No request for `generation` can be submitted until `gen_state` is released, so
            // every unread result currently in `self.rx` belongs to an older generation.
            while self.rx.try_recv().is_ok() {
                drained += 1;
            }
        }
        let n = self.image_pool.clear_queue()
            + self.doc_pool.clear_queue()
            + self.network_pool.clear_queue()
            + self.video_pool.clear_queue();
        self.inner
            .cancelled
            .fetch_add(n as u64 + drained, Ordering::Relaxed);
        self.inner.inflight.lock().retain(|_, g| *g >= generation);
    }

    /// Synchronous memory-cache lookup (no I/O).
    pub fn get_cached(
        &self,
        path: &Path,
        size: u32,
        modified: Option<SystemTime>,
        file_size: u64,
    ) -> Option<Arc<ThumbImage>> {
        let k = cache_key(path, file_size, modified, size);
        self.inner.mem.lock().get(&k)
    }

    pub fn request(&self, req: ThumbRequest) -> RequestStatus {
        let size = req.size.clamp(16, 4096);
        if let (Some(m), Some(fs)) = (req.modified, req.file_size)
            && let Some(img) = self.get_cached(&req.path, size, Some(m), fs)
        {
            self.inner.memory_hits.fetch_add(1, Ordering::Relaxed);
            return RequestStatus::MemoryHit(img);
        }
        let current = self.current_generation();
        if req.generation < current {
            return RequestStatus::Stale;
        }
        if req.generation > current {
            self.cancel_stale(req.generation);
        }
        let token = self.inner.gen_state.lock().token.clone();
        let key = (req.path.clone(), size);
        {
            let mut inf = self.inner.inflight.lock();
            if inf.contains_key(&key) {
                return RequestStatus::AlreadyInFlight;
            }
            inf.insert(key.clone(), req.generation);
        }
        let guard = InflightGuard {
            inner: self.inner.clone(),
            key,
            generation: req.generation,
        };
        let ext = ext_of(&req.path);
        let is_video = media_kind_for_ext(&ext) == MediaKind::Video;
        let is_doc = is_visual_preview_ext(&ext)
            && !matches!(media_kind_for_ext(&ext), MediaKind::Image | MediaKind::Raw);
        let pool = match pool_for(is_video, is_doc, is_network_path(&req.path)) {
            Pool::Network => &self.network_pool,
            Pool::Video => &self.video_pool,
            Pool::Doc => &self.doc_pool,
            Pool::Image => &self.image_pool,
        };
        let inner = self.inner.clone();
        let priority = req.priority;
        let task = move || inner.run(req, size, token, guard);
        match pool.submit(priority, task) {
            Ok(()) => RequestStatus::Queued,
            // The rejected closure (and its guard) is dropped → in-flight entry removed.
            Err(_) => RequestStatus::QueueFull,
        }
    }

    pub fn stats(&self) -> ThumbStats {
        let i = &self.inner;
        let mem = i.mem.lock();
        ThumbStats {
            memory_hits: i.memory_hits.load(Ordering::Relaxed),
            disk_hits: i.disk_hits.load(Ordering::Relaxed),
            generated: i.generated.load(Ordering::Relaxed),
            errors: i.errors.load(Ordering::Relaxed),
            cancelled: i.cancelled.load(Ordering::Relaxed),
            memory_bytes: mem.bytes,
            memory_entries: mem.lru.len(),
        }
    }

    pub fn in_flight(&self) -> usize {
        self.inner.inflight.lock().len()
    }

    pub fn is_idle(&self) -> bool {
        self.image_pool.is_idle()
            && self.doc_pool.is_idle()
            && self.network_pool.is_idle()
            && self.video_pool.is_idle()
    }

    pub fn clear_memory(&self) {
        let mut m = self.inner.mem.lock();
        m.lru.clear();
        m.bytes = 0;
    }

    pub fn ff_tools(&self) -> &FfTools {
        self.inner.ff_tools()
    }

    /// True if FFmpeg discovery has already run (or pre-configured tools were passed in).
    pub fn ff_tools_initialized(&self) -> bool {
        self.inner.ff.get().is_some()
    }

    /// Deletes the oldest cache files until the disk cache is ≤ `max_bytes`.
    /// Returns (files removed, bytes now used).
    pub fn prune_disk_cache(&self, max_bytes: u64) -> std::io::Result<(usize, u64)> {
        match &self.inner.cfg.cache_dir {
            Some(d) => {
                if !d.exists() {
                    return Ok((0, 0));
                }
                prune_cache_dir(d, max_bytes)
            }
            None => Ok((0, 0)),
        }
    }
}

impl Inner {
    fn ff_tools(&self) -> &FfTools {
        self.ff
            .get_or_init(|| FfTools::discover_with(self.cfg.ffmpeg_dir.as_deref()))
    }

    fn is_stale(&self, generation: u64) -> bool {
        generation < self.gen_state.lock().current
    }

    /// Runs one request. `guard` (its in-flight entry) is released before the result is
    /// sent: a client that receives the result and asks again at once queues new work,
    /// never `AlreadyInFlight` for work whose one result it already has.
    fn run(&self, req: ThumbRequest, size: u32, token: CancelToken, guard: InflightGuard) {
        if token.is_cancelled() || self.is_stale(req.generation) {
            self.cancelled.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let res = self.produce(&req, size, &token);
        if matches!(res, Err(MediaError::Cancelled)) || self.is_stale(req.generation) {
            self.cancelled.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if res.is_err() {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        drop(guard);
        let _ = self.tx.send(ThumbResult {
            path: req.path,
            size,
            generation: req.generation,
            image: res,
        });
    }

    fn produce(
        &self,
        req: &ThumbRequest,
        size: u32,
        token: &CancelToken,
    ) -> Result<Arc<ThumbImage>> {
        let (modified, file_size) = match (req.modified, req.file_size) {
            (Some(m), Some(s)) => (Some(m), s),
            _ => {
                let md = std::fs::metadata(&req.path).map_err(|e| MediaError::io(&req.path, e))?;
                (md.modified().ok(), md.len())
            }
        };
        let key = cache_key(&req.path, file_size, modified, size);
        if let Some(img) = self.mem.lock().get(&key) {
            self.memory_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(img);
        }
        if let Some(dir) = &self.cfg.cache_dir
            && let Some(img) = load_cached(dir, &key)
        {
            let img = Arc::new(img);
            self.disk_hits.fetch_add(1, Ordering::Relaxed);
            self.mem.lock().insert(key, img.clone());
            return Ok(img);
        }
        if !forge_core::cloud::background_read_allowed(&req.path) {
            return Err(MediaError::OnlineOnly);
        }
        token.check()?;
        let is_video = media_kind_for_ext(&ext_of(&req.path)) == MediaKind::Video;
        let ff = is_video.then(|| self.ff_tools());
        let img = generate_thumbnail(
            &req.path,
            size,
            &self.cfg.limits,
            ff,
            self.cfg.video_samples,
            Some(token),
        )?;
        self.generated.fetch_add(1, Ordering::Relaxed);
        if let Some(dir) = &self.cfg.cache_dir
            && let Err(e) = store_cached_with_shards(
                dir,
                &key,
                &img,
                self.cfg.jpeg_quality,
                Some(&self.shard_dirs),
            )
        {
            tracing::debug!("thumbnail cache write failed: {e}");
        }
        let img = Arc::new(img);
        self.mem.lock().insert(key, img.clone());
        Ok(img)
    }
}

// ---------------------------------------------------------------------------
// Disk cache
// ---------------------------------------------------------------------------

fn hex(k: &CacheKey) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in k {
        s.push(LUT[(b >> 4) as usize] as char);
        s.push(LUT[(b & 0x0F) as usize] as char);
    }
    s
}

fn cache_paths(dir: &Path, k: &CacheKey) -> (PathBuf, PathBuf) {
    let h = hex(k);
    let sub = dir.join(&h[..2]);
    (sub.join(format!("{h}.jpg")), sub.join(format!("{h}.png")))
}

fn decode_cached_jpeg(bytes: &[u8]) -> Option<ThumbImage> {
    if let Some(rgba) = turbojpeg_dl::decode_rgba(bytes) {
        return Some(ThumbImage::from_rgba(rgba));
    }
    let opts = zune_core::options::DecoderOptions::new_fast()
        .jpeg_set_out_colorspace(zune_core::colorspace::ColorSpace::RGBA);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), opts);
    if let Ok(rgba) = dec.decode()
        && let Some(info) = dec.info()
        && let Some(img) = RgbaImage::from_raw(info.width as u32, info.height as u32, rgba)
    {
        return Some(ThumbImage::from_rgba(img));
    }
    image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)
        .ok()
        .map(|img| ThumbImage::from_rgba(img.to_rgba8()))
}

fn load_cached(dir: &Path, k: &CacheKey) -> Option<ThumbImage> {
    let (jpg, png) = cache_paths(dir, k);
    if let Ok(bytes) = std::fs::read(&jpg) {
        if let Some(img) = decode_cached_jpeg(&bytes) {
            return Some(img);
        }
        // Corrupt cache entry: remove so it is regenerated.
        let _ = std::fs::remove_file(&jpg);
    }
    if let Ok(bytes) = std::fs::read(&png) {
        match image::load_from_memory_with_format(&bytes, image::ImageFormat::Png) {
            Ok(img) => return Some(ThumbImage::from_rgba(img.to_rgba8())),
            Err(_) => {
                let _ = std::fs::remove_file(&png);
            }
        }
    }
    None
}

#[cfg(test)]
fn store_cached(dir: &Path, k: &CacheKey, img: &ThumbImage, quality: u8) -> Result<()> {
    store_cached_with_shards(dir, k, img, quality, None)
}

fn store_cached_with_shards(
    dir: &Path,
    k: &CacheKey,
    img: &ThumbImage,
    quality: u8,
    shards: Option<&[AtomicBool; 256]>,
) -> Result<()> {
    let (jpg, png) = cache_paths(dir, k);
    let parent = jpg.parent().unwrap_or(dir).to_path_buf();
    let shard_idx = k[0] as usize;
    let need_mkdir = match shards {
        Some(flags) => !flags[shard_idx].load(Ordering::Relaxed),
        None => true,
    };
    if need_mkdir {
        std::fs::create_dir_all(&parent).map_err(|e| MediaError::io(&parent, e))?;
        if let Some(flags) = shards {
            flags[shard_idx].store(true, Ordering::Relaxed);
        }
    }
    let (px, _) = img.rgba.as_chunks::<4>();
    let opaque = px.iter().all(|p| p[3] == 255);
    let (target, buf) = if opaque {
        let buf = if let Some(encoded) =
            turbojpeg_dl::encode_rgba(&img.rgba, img.width, img.height, quality)
        {
            encoded
        } else {
            let mut buf = Vec::new();
            let rgb: Vec<u8> = px.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100))
                .encode(&rgb, img.width, img.height, image::ExtendedColorType::Rgb8)?;
            buf
        };
        (jpg, buf)
    } else {
        let mut buf = Vec::new();
        let enc = image::codecs::png::PngEncoder::new_with_quality(
            &mut buf,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Adaptive,
        );
        image::ImageEncoder::write_image(
            enc,
            &img.rgba,
            img.width,
            img.height,
            image::ExtendedColorType::Rgba8,
        )?;
        (png, buf)
    };
    // Write a private temp file, then publish it. Readers only look at `.jpg`/`.png` names,
    // so a temp file left by a crash is never read as a thumbnail.
    let tmp = match write_new_temp(&target, &buf) {
        Ok(tmp) => tmp,
        Err(e) if shards.is_some() => {
            // Shard dir may have been pruned externally; recreate once and retry.
            std::fs::create_dir_all(&parent).map_err(|io| MediaError::io(&parent, io))?;
            write_new_temp(&target, &buf).map_err(|_| e)?
        }
        Err(e) => return Err(e),
    };
    publish_new(&tmp, &target)
}

/// Writes `bytes` to a fresh temp file beside `target`. The file is created with
/// `create_new`: temp names repeat across runs (pid and sequence), and writing through an
/// existing file or hard link at that name would modify whatever it points to. A taken
/// name is skipped, and only a file this call created is ever removed.
fn write_new_temp(target: &Path, bytes: &[u8]) -> Result<PathBuf> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    write_new_temp_with(target, bytes, || TMP_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn write_new_temp_with(
    target: &Path,
    bytes: &[u8],
    mut next_seq: impl FnMut() -> u64,
) -> Result<PathBuf> {
    use std::io::Write;
    for _ in 0..64 {
        let tmp = target.with_extension(format!("tmp{}-{}", std::process::id(), next_seq()));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(MediaError::io(&tmp, e)),
        };
        if let Err(e) = file.write_all(bytes) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(MediaError::io(&tmp, e));
        }
        return Ok(tmp);
    }
    Err(MediaError::io(
        target,
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free temp name beside the cache entry",
        ),
    ))
}

/// Moves a finished temp file to `target` without replacing an existing entry
/// (`rename_no_replace` is atomic on the same volume). An existing entry is already a
/// complete thumbnail, so it is kept and the temp file is discarded.
fn publish_new(tmp: &Path, target: &Path) -> Result<()> {
    let placed = match forge_core::paths::rename_no_replace(tmp, target) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(MediaError::io(target, e)),
    };
    let _ = std::fs::remove_file(tmp);
    placed
}

/// Deletes the least-recently-modified cache files until the directory is ≤ `max_bytes`.
pub fn prune_cache_dir(dir: &Path, max_bytes: u64) -> std::io::Result<(usize, u64)> {
    let mut files = Vec::new();
    let mut total = 0u64;
    for sub in std::fs::read_dir(dir)? {
        let sub = sub?;
        if !sub.file_type()?.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(sub.path())? {
            let f = f?;
            let md = f.metadata()?;
            if md.is_file() {
                total += md.len();
                files.push((md.modified().unwrap_or(UNIX_EPOCH), md.len(), f.path()));
            }
        }
    }
    files.sort_by_key(|f| f.0);
    let mut removed = 0;
    for (_, len, p) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total -= len;
            removed += 1;
        }
    }
    Ok((removed, total))
}

// ---------------------------------------------------------------------------
// Decoding & SIMD downscaling
// ---------------------------------------------------------------------------

thread_local! {
    static SIMD_RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
    /// Reusable decode buffer for unscaled `zune-jpeg` decodes (avoids 72 MB mmap/munmap churn).
    static ZUNE_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

const MAX_ZUNE_SCRATCH: usize = 96 * 1024 * 1024;

fn target_dims(w: u32, h: u32, size: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= size {
        return (w, h);
    }
    let scale = size as f64 / long as f64;
    let tw = ((w as f64 * scale).round() as u32).clamp(1, size);
    let th = ((h as f64 * scale).round() as u32).clamp(1, size);
    (tw, th)
}

fn resize_opts(use_alpha: bool) -> ResizeOptions {
    ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
        .use_alpha(use_alpha)
}

fn rgb8_to_rgba8(rgb: &[u8], w: u32, h: u32) -> Option<RgbaImage> {
    let pixels = (w as usize).checked_mul(h as usize)?;
    if rgb.len() < pixels * 3 {
        return None;
    }
    let mut rgba = vec![255u8; pixels * 4];
    for (dst, src) in rgba.chunks_exact_mut(4).zip(rgb.chunks_exact(3)) {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
    }
    RgbaImage::from_raw(w, h, rgba)
}

fn luma8_to_rgba8(gray: &[u8], w: u32, h: u32) -> Option<RgbaImage> {
    let pixels = (w as usize).checked_mul(h as usize)?;
    if gray.len() < pixels {
        return None;
    }
    let mut rgba = vec![255u8; pixels * 4];
    for (dst, &v) in rgba.chunks_exact_mut(4).zip(gray.iter()) {
        dst[0] = v;
        dst[1] = v;
        dst[2] = v;
    }
    RgbaImage::from_raw(w, h, rgba)
}

fn resize_rgb8_to_rgba(rgb: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Option<RgbaImage> {
    if (sw, sh) == (tw, th) {
        return rgb8_to_rgba8(rgb, sw, sh);
    }
    let src = ImageRef::new(sw, sh, rgb, PixelType::U8x3).ok()?;
    let mut dst = Image::new(tw, th, PixelType::U8x3);
    SIMD_RESIZER.with(|r| r.borrow_mut().resize(&src, &mut dst, &resize_opts(false))).ok()?;
    rgb8_to_rgba8(dst.buffer(), tw, th)
}

fn resize_luma8_to_rgba(gray: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Option<RgbaImage> {
    if (sw, sh) == (tw, th) {
        return luma8_to_rgba8(gray, sw, sh);
    }
    let src = ImageRef::new(sw, sh, gray, PixelType::U8).ok()?;
    let mut dst = Image::new(tw, th, PixelType::U8);
    SIMD_RESIZER.with(|r| r.borrow_mut().resize(&src, &mut dst, &resize_opts(false))).ok()?;
    luma8_to_rgba8(dst.buffer(), tw, th)
}

fn resize_rgba8(rgba: &[u8], sw: u32, sh: u32, tw: u32, th: u32, use_alpha: bool) -> Option<RgbaImage> {
    if (sw, sh) == (tw, th) {
        return RgbaImage::from_raw(sw, sh, rgba.to_vec());
    }
    let src = ImageRef::new(sw, sh, rgba, PixelType::U8x4).ok()?;
    let mut dst = Image::new(tw, th, PixelType::U8x4);
    SIMD_RESIZER
        .with(|r| r.borrow_mut().resize(&src, &mut dst, &resize_opts(use_alpha)))
        .ok()?;
    RgbaImage::from_raw(tw, th, dst.into_vec())
}

fn apply_orientation_rgba(img: RgbaImage, orientation: u8) -> RgbaImage {
    if orientation == 1 {
        return img;
    }
    if let Some(o) = image::metadata::Orientation::from_exif(orientation) {
        let mut dyn_img = DynamicImage::ImageRgba8(img);
        dyn_img.apply_orientation(o);
        dyn_img.into_rgba8()
    } else {
        img
    }
}

fn image_limits(l: &DecodeLimits) -> Limits {
    let mut lim = Limits::default();
    lim.max_image_width = Some(65_535 * 4);
    lim.max_image_height = Some(65_535 * 4);
    lim.max_alloc = Some(l.max_alloc_bytes);
    lim
}

fn check_pixels(w: u32, h: u32, l: &DecodeLimits) -> Result<()> {
    if w == 0 || h == 0 {
        return Err(MediaError::corrupt("zero image dimension"));
    }
    if w as u64 * h as u64 > l.max_input_pixels {
        return Err(MediaError::TooLarge {
            width: w,
            height: h,
            limit: l.max_input_pixels,
        });
    }
    Ok(())
}

/// Decodes via the `image` crate after checking declared dimensions; returns the image and
/// the orientation the decoder found in its metadata (EXIF in JPEG/PNG/WebP/TIFF).
fn decode_limited(
    reader: ImageReader<impl std::io::BufRead + std::io::Seek>,
    l: &DecodeLimits,
) -> Result<(DynamicImage, u8)> {
    let mut reader = reader;
    reader.limits(image_limits(l));
    let mut dec = reader.into_decoder()?;
    let (w, h) = dec.dimensions();
    check_pixels(w, h, l)?;
    let orient = dec.orientation().map(|o| o.to_exif()).unwrap_or(1);
    let img = DynamicImage::from_decoder(dec)?;
    Ok((img, orient))
}

/// Decodes a JPEG from `bytes` with IDCT scaling (when `max_edge` is `Some` and the image is
/// larger) and SIMD downscaling, returning `(rgba, natural_unoriented_width, natural_unoriented_height)`.
///
/// Strategy:
/// 1. Linux runtime `libturbojpeg.so.0` (1/8..7/8 IDCT + SIMD directly to RGBA8) when available.
/// 2. Pure-Rust `jpeg-decoder::Decoder::scale` (1/8, 1/4, 1/2 IDCT) for large downscales.
/// 3. Pure-Rust `zune-jpeg` SIMD decoder with thread-local scratch buffer reuse.
/// 4. `image` crate fallback for exotic color spaces/edge cases.
pub fn decode_jpeg_scaled(
    bytes: &[u8],
    max_edge: Option<u32>,
    limits: &DecodeLimits,
) -> Result<(RgbaImage, u32, u32)> {
    let info = parse_jpeg_header(bytes).ok_or_else(|| MediaError::Decode("invalid JPEG".into()))?;
    check_pixels(info.width, info.height, limits)?;
    if bytes.len() <= info.sos_offset + 2 {
        return Err(MediaError::Decode("truncated JPEG".into()));
    }
    let (tw, th) = match max_edge {
        Some(edge) => target_dims(info.width, info.height, edge),
        None => (info.width, info.height),
    };

    // Tier 0: Pure-Rust 1/8 DC-only SWAR fast path for baseline JPEGs when 1/8 scale still
    // covers the requested thumbnail edge (e.g. 6000x4000 -> 750x500 for <= 750px thumbs).
    if let Some(edge) = max_edge
        && info.sof == 0xC0
        && info.width.max(info.height) / 8 >= edge
        && let Some((dc_img, orig_w, orig_h)) = jpeg_dc::decode_dc_eighth(bytes)
    {
        let out = if (dc_img.width(), dc_img.height()) == (tw, th) {
            dc_img
        } else {
            resize_rgba8(dc_img.as_raw(), dc_img.width(), dc_img.height(), tw, th, false)
                .unwrap_or(dc_img)
        };
        return Ok((out, orig_w, orig_h));
    }

    // Tier 1: Linux runtime libturbojpeg.so.0 (SIMD Huffman + fractional IDCT straight to RGBA8).
    if let Some(res) = turbojpeg_dl::decode_scaled_rgba(bytes, max_edge, info.sof == 0xC0, limits) {
        let (img, orig_w, orig_h) = res?;
        let out = if (img.width(), img.height()) == (tw, th) {
            img
        } else {
            resize_rgba8(img.as_raw(), img.width(), img.height(), tw, th, false)
                .unwrap_or(img)
        };
        return Ok((out, orig_w, orig_h));
    }

    decode_jpeg_pure_rust(bytes, info.width, info.height, tw, th, max_edge, limits)
}

/// Pure-Rust scaled JPEG decode path (Tier 2: Windows, minimal Linux/CI, or fallback when
/// Tier 0 DC-only / Tier 1 libturbojpeg do not apply).
pub(crate) fn decode_jpeg_pure_rust(
    bytes: &[u8],
    orig_w: u32,
    orig_h: u32,
    tw: u32,
    th: u32,
    max_edge: Option<u32>,
    limits: &DecodeLimits,
) -> Result<(RgbaImage, u32, u32)> {
    // 2a. Direct `zune-jpeg` SIMD decode with thread-local scratch buffer reuse.
    let need_resize = (tw, th) != (orig_w, orig_h);
    let out_cs = if need_resize {
        zune_core::colorspace::ColorSpace::RGB
    } else {
        zune_core::colorspace::ColorSpace::RGBA
    };
    let opts = zune_core::options::DecoderOptions::new_fast()
        .set_max_width(65_535 * 4)
        .set_max_height(65_535 * 4)
        .jpeg_set_out_colorspace(out_cs);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(bytes), opts);
    if dec.decode_headers().is_ok()
        && let Some(info) = dec.info()
    {
        check_pixels(info.width as u32, info.height as u32, limits)?;
        if let Some(buf_size) = dec.output_buffer_size()
            && (buf_size as u64) <= limits.max_alloc_bytes
        {
            if need_resize && buf_size <= MAX_ZUNE_SCRATCH {
                let decoded = ZUNE_SCRATCH.with(|cell| {
                    let mut scratch = cell.borrow_mut();
                    if scratch.len() < buf_size {
                        scratch.resize(buf_size, 0);
                    }
                    dec.decode_into(&mut scratch[..buf_size]).ok()?;
                    resize_rgb8_to_rgba(
                        &scratch[..buf_size],
                        info.width as u32,
                        info.height as u32,
                        tw,
                        th,
                    )
                });
                if let Some(rgba) = decoded {
                    return Ok((rgba, orig_w, orig_h));
                }
            } else if let Ok(pixels) = dec.decode() {
                let (dw, dh) = (info.width as u32, info.height as u32);
                let rgba = if need_resize {
                    resize_rgb8_to_rgba(&pixels, dw, dh, tw, th)
                } else {
                    RgbaImage::from_raw(dw, dh, pixels)
                };
                if let Some(rgba) = rgba {
                    return Ok((rgba, orig_w, orig_h));
                }
            }
        }
    }

    // 2b. Final fallback through `image` (handles exotic CMYK/YCCK/etc. and reports errors).
    let mut r = ImageReader::new(Cursor::new(bytes));
    r.set_format(image::ImageFormat::Jpeg);
    let (img, _) = decode_limited(r, limits)?;
    let rgba = if let Some(edge) = max_edge {
        fit(img, edge)
    } else {
        img.into_rgba8()
    };
    Ok((rgba, orig_w, orig_h))
}

/// Generates a thumbnail synchronously (used by the service workers; also usable directly).
///
/// * JPEG: EXIF embedded thumbnail if it is ≥ `size` and has the same aspect ratio (without
///   reading the rest of the file), else IDCT-scaled decode + SIMD downscale on a single open.
/// * RAW: smallest embedded preview ≥ `size` (largest otherwise), decoded with IDCT scaling.
/// * PNG/TIFF/WebP/GIF/BMP: `image` crate decode with pixel/alloc limits + SIMD downscale.
/// * Video: representative frame via ffmpeg (requires `ff`).
/// * HEIC/AVIF: WIC/libheif thumbnail decode when available.
pub fn generate_thumbnail(
    path: &Path,
    size: u32,
    limits: &DecodeLimits,
    ff: Option<&FfTools>,
    video_samples: usize,
    cancel: Option<&CancelToken>,
) -> Result<ThumbImage> {
    let size = size.clamp(16, 4096);
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let ext = ext_of(path);
    let check = || -> Result<()> {
        match cancel {
            Some(c) => Ok(c.check()?),
            None => Ok(()),
        }
    };

    if is_visual_preview_ext(&ext) {
        check()?;
        let img = match ext.as_str() {
            "pdf" => pdf_preview::render_pdf_thumbnail(path, size, limits, cancel)?,
            "html" | "htm" => html_preview::render_html_thumbnail(path, size, limits, cancel)?,
            "svg" => doc_preview::render_svg_thumbnail(path, size, limits)?,
            "ico" => doc_preview::render_ico_thumbnail(path, size, limits)?,
            "psd" => doc_preview::render_psd_thumbnail(path, size, limits)?,
            "docx" | "pptx" | "xlsx" | "odt" | "ods" | "odp" => {
                doc_preview::render_office_thumbnail(path, &ext, size, limits)?
            }
            "epub" => doc_preview::render_epub_thumbnail(path, size, limits)?,
            "apk" => doc_preview::render_apk_thumbnail(path, size, limits)?,
            "dwg" => doc_preview::render_dwg_thumbnail(path, size, limits)?,
            _ => unreachable!("is_visual_preview_ext matched unhandled ext: {ext}"),
        };
        check()?;
        return Ok(ThumbImage::from_rgba(img));
    }

    if media_kind_for_ext(&ext) == MediaKind::Video {
        let ff = ff.ok_or(MediaError::ToolMissing("ffmpeg"))?;
        let frame = ff.representative_frame(path, size, video_samples, cancel)?;
        let img = fit(DynamicImage::ImageRgba8(frame), size);
        return Ok(ThumbImage::from_rgba(img));
    }

    let mut file = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut head = Vec::with_capacity(128);
    (&mut file)
        .take(128)
        .read_to_end(&mut head)
        .map_err(|e| MediaError::io(path, e))?;
    if head.is_empty() {
        return Err(MediaError::corrupt("empty file"));
    }
    let fmt = detect_format(&head, &ext);
    let (rgba, orientation) = match fmt {
        ImageFormat::Jpeg => {
            let mut prefix = bin_util::read_jpeg_prefix_from_file(&mut file, path, head)?;
            let main = parse_jpeg_header(&prefix);
            if let Some(m) = main {
                check_pixels(m.width, m.height, limits)?;
            }
            let exif = image_meta::jpeg_exif_from_prefix(&prefix);
            let exif_orient = exif
                .as_ref()
                .and_then(|e| e.get_field(exif::Tag::Orientation, exif::In::PRIMARY))
                .and_then(|f| f.value.get_uint(0))
                .filter(|o| (1..=8).contains(o))
                .map(|o| o as u8);
            let thumb = exif.as_ref().and_then(|e| {
                let t = image_meta::exif_thumbnail(e)?;
                let ti = parse_jpeg_header(t)?;
                let m = main?;
                let ar_t = ti.width as f64 / ti.height.max(1) as f64;
                let ar_m = m.width as f64 / m.height.max(1) as f64;
                (ti.width.max(ti.height) >= size && (ar_t / ar_m - 1.0).abs() < 0.03)
                    .then(|| decode_jpeg_scaled(t, Some(size), limits).ok())
                    .flatten()
            });
            check()?;
            match thumb {
                Some((img, _, _)) => (img, exif_orient.unwrap_or(1)),
                None => {
                    let cap = limits.max_alloc_bytes;
                    let already = prefix.len() as u64;
                    if already > cap {
                        return Err(MediaError::corrupt("JPEG file exceeds memory limit"));
                    }
                    let max_rem = cap - already;
                    if let Ok(md) = file.metadata() {
                        let rem = md.len().saturating_sub(already);
                        if rem > max_rem {
                            return Err(MediaError::corrupt("JPEG file exceeds memory limit"));
                        }
                        if let Ok(reserve) = usize::try_from(rem)
                            && prefix.try_reserve(reserve).is_err()
                        {
                            return Err(MediaError::corrupt("JPEG file exceeds memory limit"));
                        }
                    }
                    (&mut file)
                        .take(max_rem.saturating_add(1))
                        .read_to_end(&mut prefix)
                        .map_err(|e| MediaError::io(path, e))?;
                    if prefix.len() as u64 > cap {
                        return Err(MediaError::corrupt("JPEG file exceeds memory limit"));
                    }
                    check()?;
                    let orient = exif_orient
                        .or_else(|| {
                            image_meta::jpeg_exif_from_prefix(&prefix)
                                .and_then(|e| {
                                    e.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                                        .and_then(|f| f.value.get_uint(0))
                                })
                                .filter(|o| (1..=8).contains(o))
                                .map(|o| o as u8)
                        })
                        .unwrap_or(1);
                    let (img, _, _) = decode_jpeg_scaled(&prefix, Some(size), limits)?;
                    (img, orient)
                }
            }
        }
        ImageFormat::TiffRaw | ImageFormat::Cr3 | ImageFormat::Raf => {
            let p =
                raw_preview::extract_preview_from_file(file, path, head, PreviewPick::AtLeast(size))?;
            check()?;
            let (img, _, _) = decode_jpeg_scaled(&p.jpeg, Some(size), limits)?;
            (img, p.orientation as u8)
        }
        ImageFormat::Heif => {
            drop(file);
            (
                crate::wic::decode_thumbnail_within(path, size, limits.max_input_pixels)?,
                1,
            )
        }
        _ => {
            file.seek(SeekFrom::Start(0))
                .map_err(|e| MediaError::io(path, e))?;
            let r = ImageReader::new(BufReader::new(file))
                .with_guessed_format()
                .map_err(|e| MediaError::io(path, e))?;
            if r.format().is_none() {
                return Err(MediaError::Unsupported(format!(
                    "unrecognised image format: {}",
                    path.display()
                )));
            }
            let (img, o) = decode_limited(r, limits)?;
            check()?;
            (fit(img, size), o)
        }
    };
    check()?;
    let out = apply_orientation_rgba(rgba, orientation);
    Ok(ThumbImage::from_rgba(out))
}

/// Downscales a borrowed `RgbaImage` so its long edge is ≤ `size` using SIMD convolution
/// without cloning the full source buffer first.
pub fn fit_rgba(img: &RgbaImage, size: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w.max(h) <= size {
        return img.clone();
    }
    let (tw, th) = target_dims(w, h, size);
    resize_rgba8(img.as_raw(), w, h, tw, th, true)
        .unwrap_or_else(|| image::imageops::resize(img, tw, th, image::imageops::FilterType::Triangle))
}

/// Downscales so the long edge is ≤ `size` (never upscales) using SIMD convolution
/// (`fast_image_resize`), avoiding full-resolution RGB→RGBA expansion before resizing.
pub fn fit(img: DynamicImage, size: u32) -> RgbaImage {
    let (w, h) = (img.width(), img.height());
    let long = w.max(h);
    if long <= size {
        return img.into_rgba8();
    }
    let (tw, th) = target_dims(w, h, size);
    match img {
        DynamicImage::ImageRgb8(b) => resize_rgb8_to_rgba(b.as_raw(), w, h, tw, th)
            .unwrap_or_else(|| {
                let rgba = DynamicImage::ImageRgb8(b).into_rgba8();
                image::imageops::resize(&rgba, tw, th, image::imageops::FilterType::Triangle)
            }),
        DynamicImage::ImageRgba8(b) => resize_rgba8(b.as_raw(), w, h, tw, th, true)
            .unwrap_or_else(|| {
                image::imageops::resize(&b, tw, th, image::imageops::FilterType::Triangle)
            }),
        DynamicImage::ImageLuma8(b) => resize_luma8_to_rgba(b.as_raw(), w, h, tw, th)
            .unwrap_or_else(|| {
                let rgba = DynamicImage::ImageLuma8(b).into_rgba8();
                image::imageops::resize(&rgba, tw, th, image::imageops::FilterType::Triangle)
            }),
        other => {
            let rgba = other.into_rgba8();
            resize_rgba8(rgba.as_raw(), w, h, tw, th, true).unwrap_or_else(|| {
                image::imageops::resize(&rgba, tw, th, image::imageops::FilterType::Triangle)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_images_and_videos_share_the_network_pool() {
        assert_eq!(pool_for(true, false, true), Pool::Network);
        assert_eq!(pool_for(false, false, true), Pool::Network);
        assert_eq!(pool_for(false, true, true), Pool::Network);
        assert_eq!(pool_for(true, false, false), Pool::Video);
        assert_eq!(pool_for(false, true, false), Pool::Doc);
        assert_eq!(pool_for(false, false, false), Pool::Image);
    }

    #[test]
    fn fit_never_upscales_and_keeps_aspect() {
        let img = DynamicImage::new_rgb8(100, 50);
        let t = fit(img, 256);
        assert_eq!(t.dimensions(), (100, 50));
        let img = DynamicImage::new_rgb8(6000, 4000);
        let t = fit(img, 256);
        assert_eq!(t.dimensions(), (256, 171));
        let img = DynamicImage::new_rgb8(4000, 6000);
        let t = fit(img, 300);
        assert_eq!(t.dimensions(), (200, 300));
    }

    #[test]
    fn simd_fit_preserves_colors_across_pixel_layouts() {
        let rgb = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            512,
            256,
            image::Rgb([40, 120, 220]),
        ));
        let out = fit(rgb, 128);
        assert_eq!(out.dimensions(), (128, 64));
        let p = out.get_pixel(64, 32).0;
        assert!((p[0] as i32 - 40).abs() <= 2 && (p[1] as i32 - 120).abs() <= 2 && p[3] == 255);

        let gray = DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
            400,
            200,
            image::Luma([180]),
        ));
        let out = fit(gray, 100);
        assert_eq!(out.dimensions(), (100, 50));
        assert_eq!(out.get_pixel(50, 25).0, [180, 180, 180, 255]);

        let rgba = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            400,
            400,
            image::Rgba([200, 80, 40, 128]),
        ));
        let out = fit(rgba, 100);
        assert_eq!(out.dimensions(), (100, 100));
        let p = out.get_pixel(50, 50).0;
        assert!((p[0] as i32 - 200).abs() <= 2 && (p[3] as i32 - 128).abs() <= 2);
    }

    #[test]
    fn pure_rust_scaled_jpeg_matches_dimensions_and_rejects_corrupt() {
        let img = image::RgbImage::from_fn(1200, 800, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode(img.as_raw(), 1200, 800, image::ExtendedColorType::Rgb8)
            .unwrap();
        let (rgba, w, h) =
            decode_jpeg_pure_rust(&jpeg, 1200, 800, 256, 171, Some(256), &DecodeLimits::default())
                .unwrap();
        assert_eq!((w, h), (1200, 800));
        assert_eq!(rgba.dimensions(), (256, 171));

        // Corrupt bytes fail cleanly.
        assert!(decode_jpeg_scaled(b"\xFF\xD8\xFF\xE0notajpeg", Some(128), &DecodeLimits::default()).is_err());
    }

    #[test]
    fn deferred_ff_tools_not_discovered_at_service_construction() {
        let svc = ThumbnailService::new(ThumbConfig {
            cache_dir: None,
            ff_tools: None,
            ffmpeg_dir: None,
            ..Default::default()
        });
        assert!(
            !svc.ff_tools_initialized(),
            "ThumbnailService::new must not synchronously scan PATH for ffmpeg"
        );
        let _ = svc.ff_tools();
        assert!(svc.ff_tools_initialized());
    }

    #[test]
    fn mem_cache_respects_budget() {
        let mut c = MemCache {
            lru: LruCache::unbounded(),
            bytes: 0,
            budget: 3 * (400 + std::mem::size_of::<ThumbImage>()),
        };
        for i in 0..10u8 {
            let img = Arc::new(ThumbImage {
                width: 10,
                height: 10,
                rgba: vec![0; 400],
            });
            c.insert([i; 32], img);
        }
        assert_eq!(c.lru.len(), 3);
        assert!(c.bytes <= c.budget);
        assert!(c.get(&[9; 32]).is_some());
        assert!(c.get(&[0; 32]).is_none());
    }

    #[test]
    fn temp_write_never_writes_through_an_existing_name() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("photo.jpg");
        std::fs::write(&source, b"original photo").unwrap();
        let target = dir.path().join("entry.jpg");
        // Occupy the first temp names with hard links to the photo, as a stale run with
        // the same pid or a hostile cache folder could.
        for seq in 0..8 {
            let name = target.with_extension(format!("tmp{}-{seq}", std::process::id()));
            std::fs::hard_link(&source, &name).unwrap();
        }
        let mut seq = 0;
        let tmp = write_new_temp_with(&target, b"thumbnail bytes", || {
            seq += 1;
            seq - 1
        })
        .unwrap();
        assert!(tmp.to_string_lossy().ends_with("-8"), "{}", tmp.display());
        assert_eq!(std::fs::read(&tmp).unwrap(), b"thumbnail bytes");
        assert_eq!(std::fs::read(&source).unwrap(), b"original photo");
    }

    #[test]
    fn publish_never_replaces_an_existing_entry() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("entry.jpg");
        let tmp = dir.path().join("entry.tmp1");
        std::fs::write(&target, b"first").unwrap();
        std::fs::write(&tmp, b"second").unwrap();
        publish_new(&tmp, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        assert!(!tmp.exists());

        let fresh = dir.path().join("fresh.jpg");
        std::fs::write(&tmp, b"second").unwrap();
        publish_new(&tmp, &fresh).unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"second");
        assert!(!tmp.exists());
    }

    #[test]
    fn disk_cache_round_trips_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let img =
            ThumbImage::from_rgba(RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255])));
        let key = [7u8; 32];
        store_cached(dir.path(), &key, &img, 85).unwrap();
        store_cached(dir.path(), &key, &img, 85).unwrap();
        let back = load_cached(dir.path(), &key).unwrap();
        assert_eq!((back.width, back.height), (8, 8));
        let (jpg, _) = cache_paths(dir.path(), &key);
        let names: Vec<_> = std::fs::read_dir(jpg.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names.len(),
            1,
            "only the published entry remains: {names:?}"
        );
    }

    /// A PNG whose IHDR claims `w`×`h`: enough to exercise the declared-size limit.
    fn png_claiming(w: u32, h: u32) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend(kind);
            out.extend(data);
            let mut crc = 0xFFFF_FFFFu32;
            for b in &out[start..] {
                crc ^= *b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        0xEDB8_8320 ^ (crc >> 1)
                    } else {
                        crc >> 1
                    };
                }
            }
            out.extend((!crc).to_be_bytes());
        }
        let mut ihdr = Vec::new();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 2, 0, 0, 0]); // 8-bit RGB, deflate, no filter, no interlace
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(
            &mut png,
            b"IDAT",
            &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01],
        );
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn enormous_declared_png_is_rejected_before_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.png");
        std::fs::write(&path, png_claiming(60_000, 60_000)).unwrap();
        let err =
            generate_thumbnail(&path, 256, &DecodeLimits::default(), None, 0, None).unwrap_err();
        assert!(
            matches!(
                err,
                MediaError::TooLarge {
                    width: 60_000,
                    height: 60_000,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn requests_from_an_older_generation_are_refused() {
        let svc = ThumbnailService::new(ThumbConfig {
            cache_dir: None,
            ff_tools: None,
            ..Default::default()
        });
        svc.cancel_stale(2);
        let status = svc.request(ThumbRequest::new("missing.jpg", 128).generation(1));
        assert_eq!(status, RequestStatus::Stale);
        assert_eq!(svc.current_generation(), 2);
    }

    #[test]
    fn cache_write_is_enqueued_before_result_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let photo = dir.path().join("p.jpg");
        let img = image::RgbImage::from_pixel(128, 128, image::Rgb([30, 90, 180]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
            .encode(img.as_raw(), 128, 128, image::ExtendedColorType::Rgb8)
            .unwrap();
        std::fs::write(&photo, jpeg).unwrap();

        let svc = ThumbnailService::new(ThumbConfig {
            cache_dir: Some(cache.clone()),
            ff_tools: Some(FfTools::default()),
            ..Default::default()
        });
        assert_eq!(svc.request(ThumbRequest::new(&photo, 64)), RequestStatus::Queued);
        let res = svc
            .results()
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        res.image.unwrap();

        // Immediately pruning after receiving ThumbResult must observe the enqueued write.
        let (removed, remaining) = svc.prune_disk_cache(0).unwrap();
        assert_eq!(removed, 1, "disk-cache write should have been enqueued before delivery");
        assert_eq!(remaining, 0);
    }
}
