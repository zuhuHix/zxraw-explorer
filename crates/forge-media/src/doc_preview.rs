//! Visual thumbnail renderers for vector graphics, icons, Photoshop documents, Office
//! suites, EPUB e-books, and Android APKs, plus shared software-canvas primitives used by
//! the pure-Rust PDF and HTML preview renderers.
//!
//! All parsers treat input as untrusted: reads and ZIP decompressions are capped, paths
//! are never followed outside the container, and zero new compile-time C dependencies are
//! required (Linux optionally `dlopen`s `librsvg-2.so.2` + `libcairo.so.2` at runtime).

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use image::{DynamicImage, ImageReader, Limits, RgbaImage};
use quick_xml::events::Event as XmlEvent;
use quick_xml::{Reader as XmlReader, XmlVersion};

use crate::error::{MediaError, Result};
use crate::thumbs::{DecodeLimits, decode_jpeg_scaled, fit, fit_rgba};

const MAX_SVG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ICO_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PSD_RESOURCES_BYTES: usize = 16 * 1024 * 1024;
const MAX_ZIP_THUMB_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_XML_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ZIP_ENTRIES_SCAN: usize = 4096;

// ---------------------------------------------------------------------------
// Shared Cairo ARGB32 -> straight RGBA8 conversion
// ---------------------------------------------------------------------------

/// Converts a Cairo `CAIRO_FORMAT_ARGB32` premultiplied buffer (native-endian `0xAARRGGBB`
/// per pixel) into a tightly packed straight-alpha `RgbaImage`.
#[cfg(target_os = "linux")]
pub(crate) fn cairo_argb32_to_rgba(
    data: &[u8],
    stride: usize,
    width: u32,
    height: u32,
) -> Option<RgbaImage> {
    let w = width as usize;
    let h = height as usize;
    let min_stride = w.checked_mul(4)?;
    if stride < min_stride || data.len() < stride.checked_mul(h)? {
        return None;
    }
    let mut out = vec![0u8; w.checked_mul(h)?.checked_mul(4)?];
    for y in 0..h {
        let src_row = &data[y * stride..y * stride + min_stride];
        let dst_row = &mut out[y * min_stride..(y + 1) * min_stride];
        for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            let word = u32::from_ne_bytes([src_px[0], src_px[1], src_px[2], src_px[3]]);
            let a = ((word >> 24) & 0xFF) as u8;
            let r = ((word >> 16) & 0xFF) as u8;
            let g = ((word >> 8) & 0xFF) as u8;
            let b = (word & 0xFF) as u8;
            if a == 255 {
                dst_px[0] = r;
                dst_px[1] = g;
                dst_px[2] = b;
                dst_px[3] = 255;
            } else if a == 0 {
                dst_px.fill(0);
            } else {
                let a32 = a as u32;
                let half = a32 / 2;
                dst_px[0] = ((r as u32 * 255 + half) / a32).min(255) as u8;
                dst_px[1] = ((g as u32 * 255 + half) / a32).min(255) as u8;
                dst_px[2] = ((b as u32 * 255 + half) / a32).min(255) as u8;
                dst_px[3] = a;
            }
        }
    }
    RgbaImage::from_raw(width, height, out)
}

// ---------------------------------------------------------------------------
// Shared lightweight RGBA software canvas + crisp 5x7 bitmap font
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(r, g, b, 255)
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self(self.0, self.1, self.2, a)
    }

    pub fn luma(self) -> f32 {
        0.2126 * self.0 as f32 + 0.7152 * self.1 as f32 + 0.0722 * self.2 as f32
    }

    pub fn is_dark(self) -> bool {
        self.luma() < 128.0
    }

    pub fn blend(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let inv = 1.0 - t;
        Self(
            (self.0 as f32 * inv + other.0 as f32 * t).round() as u8,
            (self.1 as f32 * inv + other.1 as f32 * t).round() as u8,
            (self.2 as f32 * inv + other.2 as f32 * t).round() as u8,
            (self.3 as f32 * inv + other.3 as f32 * t).round() as u8,
        )
    }
}

pub(crate) struct Canvas {
    pub width: u32,
    pub height: u32,
    buf: Vec<u8>,
}

impl Canvas {
    pub fn new(width: u32, height: u32, bg: Rgba) -> Self {
        let pixels = (width as usize).saturating_mul(height as usize);
        let mut buf = vec![0u8; pixels * 4];
        for px in buf.chunks_exact_mut(4) {
            px[0] = bg.0;
            px[1] = bg.1;
            px[2] = bg.2;
            px[3] = bg.3;
        }
        Self { width, height, buf }
    }

    pub fn into_image(self) -> RgbaImage {
        RgbaImage::from_raw(self.width, self.height, self.buf)
            .expect("canvas buffer matches dimensions")
    }

    #[inline]
    pub fn blend_pixel(&mut self, x: i32, y: i32, c: Rgba) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 || c.3 == 0 {
            return;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        if c.3 == 255 {
            self.buf[idx] = c.0;
            self.buf[idx + 1] = c.1;
            self.buf[idx + 2] = c.2;
            self.buf[idx + 3] = 255;
            return;
        }
        let sa = c.3 as u32;
        let da = self.buf[idx + 3] as u32;
        let inv_sa = 255 - sa;
        let out_a = sa + (da * inv_sa + 127) / 255;
        if out_a == 0 {
            return;
        }
        let blend_ch = |sc: u8, dc: u8| -> u8 {
            let num = sc as u32 * sa * 255 + dc as u32 * da * inv_sa;
            ((num + out_a * 127) / (out_a * 255)).min(255) as u8
        };
        self.buf[idx] = blend_ch(c.0, self.buf[idx]);
        self.buf[idx + 1] = blend_ch(c.1, self.buf[idx + 1]);
        self.buf[idx + 2] = blend_ch(c.2, self.buf[idx + 2]);
        self.buf[idx + 3] = out_a.min(255) as u8;
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgba) {
        if w <= 0 || h <= 0 || c.3 == 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(w).min(self.width as i32);
        let y1 = y.saturating_add(h).min(self.height as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend_pixel(px, py, c);
            }
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, t: i32, c: Rgba) {
        if w <= 0 || h <= 0 || t <= 0 {
            return;
        }
        let t = t.min(w).min(h);
        let inner_h = h.saturating_sub(t.saturating_mul(2)).max(0);
        self.fill_rect(x, y, w, t, c);
        self.fill_rect(x, y.saturating_add(h).saturating_sub(t), w, t, c);
        self.fill_rect(x, y.saturating_add(t), t, inner_h, c);
        self.fill_rect(
            x.saturating_add(w).saturating_sub(t),
            y.saturating_add(t),
            t,
            inner_h,
            c,
        );
    }

    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, c: Rgba) {
        if w <= 0 || h <= 0 || c.3 == 0 {
            return;
        }
        let r = r.max(0).min(w / 2).min(h / 2);
        if r == 0 {
            self.fill_rect(x, y, w, h, c);
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(w).min(self.width as i32);
        let y1 = y.saturating_add(h).min(self.height as i32);
        let x_left_c = x.saturating_add(r);
        let x_right_c = x.saturating_add(w).saturating_sub(r);
        let y_top_c = y.saturating_add(r);
        let y_bot_c = y.saturating_add(h).saturating_sub(r);
        let rf = r as f32;
        for py in y0..y1 {
            let cy = if py < y_top_c {
                y_top_c as f32 - 0.5
            } else if py >= y_bot_c {
                y_bot_c as f32 - 0.5
            } else {
                py as f32
            };
            let dy = py as f32 - cy;
            for px in x0..x1 {
                let cx = if px < x_left_c {
                    x_left_c as f32 - 0.5
                } else if px >= x_right_c {
                    x_right_c as f32 - 0.5
                } else {
                    px as f32
                };
                if (cx - px as f32).abs() < 0.01 && dy.abs() < 0.01 {
                    self.blend_pixel(px, py, c);
                    continue;
                }
                let dx = px as f32 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (rf - dist + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = ((c.3 as f32) * cov).round() as u8;
                    self.blend_pixel(px, py, c.with_alpha(a));
                }
            }
        }
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgba) {
        if r <= 0.0 || c.3 == 0 {
            return;
        }
        let x0 = (cx - r - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - r - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + r + 1.0).ceil().min(self.width as f32) as i32;
        let y1 = (cy + r + 1.0).ceil().min(self.height as f32) as i32;
        for py in y0..y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel(px, py, c.with_alpha(((c.3 as f32) * cov).round() as u8));
                }
            }
        }
    }

    pub fn fill_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, c: Rgba) {
        if rx <= 0.0 || ry <= 0.0 || c.3 == 0 {
            return;
        }
        let x0 = (cx - rx - 1.0).floor().max(0.0) as i32;
        let y0 = (cy - ry - 1.0).floor().max(0.0) as i32;
        let x1 = (cx + rx + 1.0).ceil().min(self.width as f32) as i32;
        let y1 = (cy + ry + 1.0).ceil().min(self.height as f32) as i32;
        let edge = 1.0 / rx.min(ry).max(1.0);
        for py in y0..y1 {
            let ny = (py as f32 + 0.5 - cy) / ry;
            for px in x0..x1 {
                let nx = (px as f32 + 0.5 - cx) / rx;
                let d = (nx * nx + ny * ny).sqrt();
                let cov = ((1.0 - d) / edge + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel(px, py, c.with_alpha(((c.3 as f32) * cov).round() as u8));
                }
            }
        }
    }

    pub fn draw_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, thickness: f32, c: Rgba) {
        if c.3 == 0 || thickness <= 0.0 {
            return;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = (dx * dx + dy * dy).sqrt();
        let r = (thickness * 0.5).max(0.5);
        if len < 0.001 {
            self.fill_circle(x0, y0, r, c);
            return;
        }
        let min_x = (x0.min(x1) - r - 1.0).floor().max(0.0) as i32;
        let min_y = (y0.min(y1) - r - 1.0).floor().max(0.0) as i32;
        let max_x = (x0.max(x1) + r + 1.0).ceil().min(self.width as f32) as i32;
        let max_y = (y0.max(y1) + r + 1.0).ceil().min(self.height as f32) as i32;
        let len2 = dx * dx + dy * dy;
        for py in min_y..max_y {
            let pfy = py as f32 + 0.5;
            for px in min_x..max_x {
                let pfx = px as f32 + 0.5;
                let t = (((pfx - x0) * dx + (pfy - y0) * dy) / len2).clamp(0.0, 1.0);
                let cx = x0 + t * dx;
                let cy = y0 + t * dy;
                let dist = ((pfx - cx).powi(2) + (pfy - cy).powi(2)).sqrt();
                let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_pixel(px, py, c.with_alpha(((c.3 as f32) * cov).round() as u8));
                }
            }
        }
    }

    pub fn fill_polygon(&mut self, pts: &[(f32, f32)], c: Rgba) {
        if pts.len() < 3 || c.3 == 0 {
            return;
        }
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(_, y) in pts {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let y0 = min_y.floor().max(0.0) as i32;
        let y1 = max_y.ceil().min(self.height as f32) as i32;
        let mut nodes = Vec::with_capacity(pts.len());
        for py in y0..y1 {
            let sy = py as f32 + 0.5;
            nodes.clear();
            let mut j = pts.len() - 1;
            for i in 0..pts.len() {
                let (xi, yi) = pts[i];
                let (xj, yj) = pts[j];
                if (yi < sy && yj >= sy) || (yj < sy && yi >= sy) {
                    let ix = xi + (sy - yi) / (yj - yi) * (xj - xi);
                    nodes.push(ix);
                }
                j = i;
            }
            nodes.sort_by(|a, b| a.total_cmp(b));
            for pair in nodes.chunks_exact(2) {
                let sx0 = pair[0].floor().max(0.0) as i32;
                let sx1 = pair[1].ceil().min(self.width as f32) as i32;
                for px in sx0..sx1 {
                    self.blend_pixel(px, py, c);
                }
            }
        }
    }

    /// Blits `img` scaled to fit inside `(x, y, max_w, max_h)` while preserving aspect ratio.
    /// Returns the actual placed `(draw_w, draw_h)`.
    pub fn blit_fit(
        &mut self,
        img: &RgbaImage,
        x: i32,
        y: i32,
        max_w: u32,
        max_h: u32,
    ) -> (u32, u32) {
        if img.width() == 0 || img.height() == 0 || max_w == 0 || max_h == 0 {
            return (0, 0);
        }
        let scale = (max_w as f64 / img.width() as f64)
            .min(max_h as f64 / img.height() as f64)
            .min(1.0);
        let tw = ((img.width() as f64 * scale).round() as u32).clamp(1, max_w);
        let th = ((img.height() as f64 * scale).round() as u32).clamp(1, max_h);
        let resized = if (tw, th) == img.dimensions() {
            img.clone()
        } else {
            image::imageops::resize(img, tw, th, image::imageops::FilterType::Triangle)
        };
        let ox = x + ((max_w - tw) / 2) as i32;
        let oy = y + ((max_h - th) / 2) as i32;
        for py in 0..th {
            for px in 0..tw {
                let p = resized.get_pixel(px, py).0;
                self.blend_pixel(ox + px as i32, oy + py as i32, Rgba(p[0], p[1], p[2], p[3]));
            }
        }
        (tw, th)
    }

    /// Draws single-line clipped text with the built-in 5x7 crisp bitmap font.
    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: i32, max_w: i32, c: Rgba) {
        let scale = scale.max(1);
        let advance = 6 * scale;
        let mut cx = x;
        let limit = x + max_w;
        for ch in text.chars() {
            if cx + 5 * scale > limit {
                break;
            }
            let glyph = glyph_5x7(fold_char(ch));
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if (bits & (1 << (4 - col))) != 0 {
                        self.fill_rect(
                            cx + col * scale,
                            y + (row as i32) * scale,
                            scale,
                            scale,
                            c,
                        );
                    }
                }
            }
            cx += advance;
        }
    }

    /// Draws word-wrapped text up to `max_lines`, returning the Y coordinate below the last
    /// drawn line.
    pub fn draw_text_wrapped(
        &mut self,
        x: i32,
        mut y: i32,
        text: &str,
        scale: i32,
        max_w: i32,
        max_lines: usize,
        c: Rgba,
    ) -> i32 {
        let scale = scale.max(1);
        let advance = (6 * scale).max(1);
        let max_chars = (max_w / advance).max(1) as usize;
        let line_h = 9 * scale;
        let mut lines_drawn = 0;
        let mut line = String::new();
        for word in text.split_whitespace() {
            if lines_drawn >= max_lines {
                break;
            }
            let wlen = word.chars().count();
            if !line.is_empty() && line.chars().count() + 1 + wlen > max_chars {
                self.draw_text(x, y, &line, scale, max_w, c);
                y += line_h;
                lines_drawn += 1;
                line.clear();
                if lines_drawn >= max_lines {
                    break;
                }
            }
            if !line.is_empty() {
                line.push(' ');
            }
            if wlen > max_chars && line.is_empty() {
                let trunc: String = word.chars().take(max_chars).collect();
                line.push_str(&trunc);
            } else {
                line.push_str(word);
            }
        }
        if !line.is_empty() && lines_drawn < max_lines {
            self.draw_text(x, y, &line, scale, max_w, c);
            y += line_h;
        }
        y
    }
}

fn fold_char(ch: char) -> u8 {
    match ch {
        ' '..='~' => ch as u8,
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' => b'a',
        'Á' | 'À' | 'Â' | 'Ã' | 'Ä' | 'Å' => b'A',
        'é' | 'è' | 'ê' | 'ë' => b'e',
        'É' | 'È' | 'Ê' | 'Ë' => b'E',
        'í' | 'ì' | 'î' | 'ï' => b'i',
        'Í' | 'Ì' | 'Î' | 'Ï' => b'I',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' => b'o',
        'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => b'O',
        'ú' | 'ù' | 'û' | 'ü' => b'u',
        'Ú' | 'Ù' | 'Û' | 'Ü' => b'U',
        'ç' => b'c',
        'Ç' => b'C',
        'ñ' => b'n',
        'Ñ' => b'N',
        '\u{2013}' | '\u{2014}' => b'-',
        '\u{2018}' | '\u{2019}' => b'\'',
        '\u{201C}' | '\u{201D}' => b'"',
        '\u{2022}' => b'*',
        _ => b' ',
    }
}

/// Compact 5×7 bitmap font for printable ASCII (0x20..=0x7E). Each row uses bits 4..=0.
fn glyph_5x7(b: u8) -> [u8; 7] {
    const FONT: [[u8; 7]; 95] = [
        [0, 0, 0, 0, 0, 0, 0],                         // ' '
        [4, 4, 4, 4, 4, 0, 4],                         // !
        [10, 10, 0, 0, 0, 0, 0],                       // "
        [10, 31, 10, 10, 31, 10, 0],                   // #
        [4, 15, 20, 14, 5, 30, 4],                     // $
        [24, 25, 2, 4, 8, 19, 3],                      // %
        [12, 18, 20, 8, 21, 18, 13],                   // &
        [4, 4, 8, 0, 0, 0, 0],                         // '
        [2, 4, 8, 8, 8, 4, 2],                         // (
        [8, 4, 2, 2, 2, 4, 8],                         // )
        [0, 4, 21, 14, 21, 4, 0],                      // *
        [0, 4, 4, 31, 4, 4, 0],                        // +
        [0, 0, 0, 0, 0, 4, 8],                         // ,
        [0, 0, 0, 31, 0, 0, 0],                        // -
        [0, 0, 0, 0, 0, 0, 4],                         // .
        [0, 1, 2, 4, 8, 16, 0],                        // /
        [14, 17, 19, 21, 25, 17, 14],                  // 0
        [4, 12, 4, 4, 4, 4, 14],                       // 1
        [14, 17, 1, 6, 8, 16, 31],                     // 2
        [30, 1, 1, 14, 1, 1, 30],                      // 3
        [2, 6, 10, 18, 31, 2, 2],                      // 4
        [31, 16, 30, 1, 1, 17, 14],                    // 5
        [6, 8, 16, 30, 17, 17, 14],                    // 6
        [31, 1, 2, 4, 8, 8, 8],                        // 7
        [14, 17, 17, 14, 17, 17, 14],                  // 8
        [14, 17, 17, 15, 1, 2, 12],                    // 9
        [0, 0, 4, 0, 0, 4, 0],                         // :
        [0, 0, 4, 0, 0, 4, 8],                         // ;
        [2, 4, 8, 16, 8, 4, 2],                        // <
        [0, 0, 31, 0, 31, 0, 0],                       // =
        [8, 4, 2, 1, 2, 4, 8],                         // >
        [14, 17, 1, 2, 4, 0, 4],                       // ?
        [14, 17, 23, 21, 23, 16, 14],                  // @
        [14, 17, 17, 31, 17, 17, 17],                  // A
        [30, 17, 17, 30, 17, 17, 30],                  // B
        [14, 17, 16, 16, 16, 17, 14],                  // C
        [30, 17, 17, 17, 17, 17, 30],                  // D
        [31, 16, 16, 30, 16, 16, 31],                  // E
        [31, 16, 16, 30, 16, 16, 16],                  // F
        [14, 17, 16, 23, 17, 17, 15],                  // G
        [17, 17, 17, 31, 17, 17, 17],                  // H
        [14, 4, 4, 4, 4, 4, 14],                       // I
        [7, 2, 2, 2, 18, 18, 12],                      // J
        [17, 18, 20, 24, 20, 18, 17],                  // K
        [16, 16, 16, 16, 16, 16, 31],                  // L
        [17, 27, 21, 21, 17, 17, 17],                  // M
        [17, 25, 21, 19, 17, 17, 17],                  // N
        [14, 17, 17, 17, 17, 17, 14],                  // O
        [30, 17, 17, 30, 16, 16, 16],                  // P
        [14, 17, 17, 17, 21, 18, 13],                  // Q
        [30, 17, 17, 30, 20, 18, 17],                  // R
        [14, 17, 16, 14, 1, 17, 14],                   // S
        [31, 4, 4, 4, 4, 4, 4],                        // T
        [17, 17, 17, 17, 17, 17, 14],                  // U
        [17, 17, 17, 17, 17, 10, 4],                   // V
        [17, 17, 17, 21, 21, 27, 17],                  // W
        [17, 17, 10, 4, 10, 17, 17],                   // X
        [17, 17, 10, 4, 4, 4, 4],                      // Y
        [31, 1, 2, 4, 8, 16, 31],                      // Z
        [14, 8, 8, 8, 8, 8, 14],                       // [
        [0, 16, 8, 4, 2, 1, 0],                        // \
        [14, 2, 2, 2, 2, 2, 14],                       // ]
        [4, 10, 17, 0, 0, 0, 0],                       // ^
        [0, 0, 0, 0, 0, 0, 31],                        // _
        [8, 4, 0, 0, 0, 0, 0],                         // `
        [0, 0, 14, 1, 15, 17, 15],                     // a
        [16, 16, 30, 17, 17, 17, 30],                  // b
        [0, 0, 14, 16, 16, 17, 14],                    // c
        [1, 1, 15, 17, 17, 17, 15],                    // d
        [0, 0, 14, 17, 31, 16, 14],                    // e
        [6, 8, 30, 8, 8, 8, 8],                        // f
        [0, 0, 15, 17, 15, 1, 14],                     // g
        [16, 16, 30, 17, 17, 17, 17],                  // h
        [4, 0, 12, 4, 4, 4, 14],                       // i
        [2, 0, 6, 2, 2, 18, 12],                       // j
        [16, 16, 18, 20, 24, 20, 18],                  // k
        [12, 4, 4, 4, 4, 4, 14],                       // l
        [0, 0, 26, 21, 21, 17, 17],                    // m
        [0, 0, 30, 17, 17, 17, 17],                    // n
        [0, 0, 14, 17, 17, 17, 14],                    // o
        [0, 0, 30, 17, 30, 16, 16],                    // p
        [0, 0, 15, 17, 15, 1, 1],                      // q
        [0, 0, 22, 24, 16, 16, 16],                    // r
        [0, 0, 15, 16, 14, 1, 30],                     // s
        [8, 8, 30, 8, 8, 9, 6],                        // t
        [0, 0, 17, 17, 17, 19, 13],                    // u
        [0, 0, 17, 17, 17, 10, 4],                     // v
        [0, 0, 17, 17, 21, 21, 10],                    // w
        [0, 0, 17, 10, 4, 10, 17],                     // x
        [0, 0, 17, 17, 15, 1, 14],                     // y
        [0, 0, 31, 2, 4, 8, 31],                       // z
        [2, 4, 4, 8, 4, 4, 2],                         // {
        [4, 4, 4, 4, 4, 4, 4],                         // |
        [8, 4, 4, 2, 4, 4, 8],                         // }
        [0, 0, 8, 21, 2, 0, 0],                        // ~
    ];
    let idx = b.saturating_sub(0x20) as usize;
    FONT.get(idx).copied().unwrap_or([0; 7])
}

// ---------------------------------------------------------------------------
// Shared document page & spreadsheet miniature renderers
// ---------------------------------------------------------------------------

/// Renders a crisp portrait document page preview (white sheet, subtle border, accent top
/// hairline, title, real body lines, optional embedded image, and quiet footer label).
pub(crate) fn render_document_page(
    size: u32,
    accent: Rgba,
    badge: &str,
    title: &str,
    body_lines: &[String],
    footer_right: Option<&str>,
    embedded_image: Option<&RgbaImage>,
) -> RgbaImage {
    // Render at crisp A4-like portrait logical canvas and SIMD-downscale to `size`.
    let base_h = size.clamp(192, 512);
    let base_w = ((base_h as f32 * 0.75).round() as u32).max(144);
    let mut c = Canvas::new(base_w, base_h, Rgba::rgb(250, 250, 252));
    let w = base_w as i32;
    let h = base_h as i32;

    // Quiet hairline frame and thin top accent bar.
    c.stroke_rect(0, 0, w, h, 1, Rgba::rgb(214, 218, 224));
    c.fill_rect(1, 1, w - 2, 4, accent);

    let pad = (w / 12).max(12);
    let content_w = (w - pad * 2).max(24);
    let mut y = pad + 6;

    // Title.
    let title_scale = if base_h >= 340 { 2 } else { 1 };
    let clean_title = title.trim();
    if !clean_title.is_empty() {
        y = c.draw_text_wrapped(
            pad,
            y,
            clean_title,
            title_scale,
            content_w,
            2,
            Rgba::rgb(24, 27, 34),
        );
        y += 4;
        c.fill_rect(pad, y, (content_w / 3).max(24), 2, accent.with_alpha(180));
        y += 10;
    }

    // Optional embedded figure.
    let footer_h = 26;
    let body_limit = h - footer_h - 8;
    if let Some(img) = embedded_image
        && y + 48 < body_limit
    {
        let img_h = ((body_limit - y) / 2).clamp(44, 150) as u32;
        let (_, placed_h) = c.blit_fit(img, pad, y, content_w as u32, img_h);
        if placed_h > 0 {
            y += placed_h as i32 + 10;
        }
    }

    // Real body lines or structured placeholder bars when text is unavailable.
    let body_scale = 1;
    let ink = Rgba::rgb(68, 74, 86);
    let mut drew_text = false;
    for line in body_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            y += 5;
            continue;
        }
        if y + 10 > body_limit {
            break;
        }
        let max_lines = ((body_limit - y) / 10).clamp(1, 3) as usize;
        y = c.draw_text_wrapped(pad, y, trimmed, body_scale, content_w, max_lines, ink);
        y += 4;
        drew_text = true;
    }
    if !drew_text {
        // Subtle skeleton text bars so scanned / empty-text PDFs still read as document pages.
        let bar_c = Rgba::rgb(220, 224, 232);
        let widths = [100, 92, 96, 72, 0, 95, 88, 94, 60, 0, 90, 82];
        for &pct in &widths {
            if y + 6 > body_limit {
                break;
            }
            if pct == 0 {
                y += 8;
                continue;
            }
            let bw = (content_w * pct) / 100;
            c.fill_rounded_rect(pad, y, bw, 4, 2, bar_c);
            y += 10;
        }
    }

    // Subtle footer rule + document type label + optional page count.
    let fy = h - footer_h;
    c.fill_rect(1, fy, w - 2, footer_h - 1, Rgba::rgb(243, 245, 248));
    c.fill_rect(1, fy, w - 2, 1, Rgba::rgb(224, 228, 234));
    c.fill_rounded_rect(pad, fy + 6, (badge.len() as i32 * 6 + 10).max(26), 13, 3, accent);
    c.draw_text(pad + 5, fy + 9, badge, 1, 80, Rgba::rgb(255, 255, 255));
    if let Some(right) = footer_right {
        let rw = right.chars().count() as i32 * 6;
        let rx = (w - pad - rw).max(pad + 44);
        c.draw_text(rx, fy + 9, right, 1, w - pad - rx, Rgba::rgb(104, 112, 126));
    }

    fit_rgba(&c.into_image(), size)
}

/// Renders a crisp miniature spreadsheet preview (gridlines, column headers A..F, row
/// indices, and actual cell text from sheet 1).
pub(crate) fn render_spreadsheet_grid(
    size: u32,
    sheet_title: &str,
    badge: &str,
    rows: &[Vec<String>],
) -> RgbaImage {
    let base_w = size.clamp(256, 512);
    let base_h = ((base_w as f32 * 0.75).round() as u32).max(192);
    let mut c = Canvas::new(base_w, base_h, Rgba::rgb(252, 253, 252));
    let w = base_w as i32;
    let h = base_h as i32;
    let green = Rgba::rgb(33, 115, 70);
    let grid = Rgba::rgb(218, 224, 220);

    // Top sheet header bar.
    c.fill_rect(0, 0, w, 22, green);
    let badge_w = (badge.len() as i32 * 6).max(24);
    c.draw_text(8, 7, sheet_title, 1, w - badge_w - 20, Rgba::rgb(255, 255, 255));
    c.draw_text(w - badge_w - 8, 7, badge, 1, badge_w + 4, Rgba::rgb(212, 238, 222));

    let num_cols: usize = 5;
    let row_num_w = 22;
    let col_w = ((w - row_num_w - 1) / num_cols as i32).max(24);
    let header_y = 22;
    let header_h = 16;

    // Column header bar (A..E).
    c.fill_rect(0, header_y, w, header_h, Rgba::rgb(238, 243, 240));
    c.fill_rect(0, header_y + header_h - 1, w, 1, grid);
    for col in 0..num_cols {
        let cx = row_num_w + col as i32 * col_w;
        c.fill_rect(cx, header_y, 1, h - header_y, grid);
        let label = ((b'A' + col as u8) as char).to_string();
        c.draw_text(
            cx + (col_w / 2) - 3,
            header_y + 4,
            &label,
            1,
            col_w - 4,
            Rgba::rgb(78, 92, 84),
        );
    }

    let row_h = 16;
    let start_y = header_y + header_h;
    let max_rows = ((h - start_y) / row_h).max(1) as usize;

    for r in 0..max_rows {
        let ry = start_y + r as i32 * row_h;
        if r == 0 && !rows.is_empty() {
            c.fill_rect(row_num_w + 1, ry, w - row_num_w - 1, row_h, Rgba::rgb(235, 245, 239));
        } else if r % 2 == 1 {
            c.fill_rect(row_num_w + 1, ry, w - row_num_w - 1, row_h, Rgba::rgb(248, 250, 249));
        }
        // Row number gutter.
        c.fill_rect(0, ry, row_num_w, row_h, Rgba::rgb(242, 245, 243));
        c.fill_rect(0, ry + row_h - 1, w, 1, grid);
        let rn = (r + 1).to_string();
        c.draw_text(4, ry + 4, &rn, 1, row_num_w - 6, Rgba::rgb(110, 120, 114));

        if let Some(row) = rows.get(r) {
            let ink = if r == 0 {
                Rgba::rgb(24, 48, 34)
            } else {
                Rgba::rgb(46, 54, 50)
            };
            for col in 0..num_cols {
                if let Some(val) = row.get(col)
                    && !val.trim().is_empty()
                {
                    let cx = row_num_w + col as i32 * col_w + 4;
                    c.draw_text(cx, ry + 4, val.trim(), 1, col_w - 8, ink);
                }
            }
        }
    }
    // Vertical gridlines over rows.
    for col in 0..num_cols {
        let cx = row_num_w + col as i32 * col_w;
        c.fill_rect(cx, header_y, 1, h - header_y, grid);
    }
    c.stroke_rect(0, 0, w, h, 1, Rgba::rgb(196, 206, 200));

    fit_rgba(&c.into_image(), size)
}

// ---------------------------------------------------------------------------
// SVG thumbnail renderer (Linux runtime dlopen librsvg-2 + pure-Rust fallback)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod rsvg_dl {
    use std::ffi::{CStr, c_double, c_int, c_void};
    use std::sync::OnceLock;

    use image::RgbaImage;
    use parking_lot::Mutex;

    use super::cairo_argb32_to_rgba;

    const CAIRO_FORMAT_ARGB32: c_int = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RsvgRectangle {
        x: c_double,
        y: c_double,
        width: c_double,
        height: c_double,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RsvgDimensionData {
        width: c_int,
        height: c_int,
        em: c_double,
        ex: c_double,
    }

    type FnRsvgNewFromData =
        unsafe extern "C" fn(*const u8, usize, *mut *mut c_void) -> *mut c_void;
    type FnRsvgGetIntrinsicSize =
        unsafe extern "C" fn(*mut c_void, *mut c_double, *mut c_double) -> c_int;
    type FnRsvgGetDimensions = unsafe extern "C" fn(*mut c_void, *mut RsvgDimensionData);
    type FnRsvgRenderDocument =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const RsvgRectangle, *mut *mut c_void) -> c_int;
    type FnRsvgRenderCairo = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

    type FnCairoSurfaceCreate = unsafe extern "C" fn(c_int, c_int, c_int) -> *mut c_void;
    type FnCairoCreate = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnCairoDestroy = unsafe extern "C" fn(*mut c_void);
    type FnCairoSurfaceDestroy = unsafe extern "C" fn(*mut c_void);
    type FnCairoSurfaceFlush = unsafe extern "C" fn(*mut c_void);
    type FnCairoSurfaceStatus = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnCairoSurfaceData = unsafe extern "C" fn(*mut c_void) -> *const u8;
    type FnCairoSurfaceStride = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnCairoScale = unsafe extern "C" fn(*mut c_void, c_double, c_double);

    type FnGObjectUnref = unsafe extern "C" fn(*mut c_void);
    type FnGErrorFree = unsafe extern "C" fn(*mut c_void);

    struct RsvgApi {
        _rsvg: *mut c_void,
        _cairo: *mut c_void,
        _gobject: *mut c_void,
        _glib: *mut c_void,
        new_from_data: FnRsvgNewFromData,
        get_intrinsic_size: Option<FnRsvgGetIntrinsicSize>,
        get_dimensions: Option<FnRsvgGetDimensions>,
        render_document: Option<FnRsvgRenderDocument>,
        render_cairo: Option<FnRsvgRenderCairo>,
        surface_create: FnCairoSurfaceCreate,
        cairo_create: FnCairoCreate,
        cairo_destroy: FnCairoDestroy,
        surface_destroy: FnCairoSurfaceDestroy,
        surface_flush: FnCairoSurfaceFlush,
        surface_status: FnCairoSurfaceStatus,
        surface_data: FnCairoSurfaceData,
        surface_stride: FnCairoSurfaceStride,
        cairo_scale: FnCairoScale,
        g_object_unref: FnGObjectUnref,
        g_error_free: FnGErrorFree,
        lock: Mutex<()>,
    }

    unsafe impl Send for RsvgApi {}
    unsafe impl Sync for RsvgApi {}

    unsafe fn sym<T: Copy>(lib: *mut c_void, name: &'static CStr) -> Option<T> {
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute_copy(&ptr) })
    }

    fn load_api() -> Option<RsvgApi> {
        let flags = libc::RTLD_LAZY | libc::RTLD_LOCAL;
        let rsvg = unsafe { libc::dlopen(c"librsvg-2.so.2".as_ptr(), flags) };
        if rsvg.is_null() {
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
                libc::dlclose(rsvg);
            }
            return None;
        }
        let loaded = unsafe {
            (|| -> Option<RsvgApi> {
                let new_from_data: FnRsvgNewFromData = sym(rsvg, c"rsvg_handle_new_from_data")?;
                let get_intrinsic_size =
                    sym::<FnRsvgGetIntrinsicSize>(rsvg, c"rsvg_handle_get_intrinsic_size_in_pixels");
                let get_dimensions = sym::<FnRsvgGetDimensions>(rsvg, c"rsvg_handle_get_dimensions");
                let render_document =
                    sym::<FnRsvgRenderDocument>(rsvg, c"rsvg_handle_render_document");
                let render_cairo = sym::<FnRsvgRenderCairo>(rsvg, c"rsvg_handle_render_cairo");
                if render_document.is_none() && render_cairo.is_none() {
                    return None;
                }
                Some(RsvgApi {
                    _rsvg: rsvg,
                    _cairo: cairo,
                    _gobject: gobject,
                    _glib: glib,
                    new_from_data,
                    get_intrinsic_size,
                    get_dimensions,
                    render_document,
                    render_cairo,
                    surface_create: sym(cairo, c"cairo_image_surface_create")?,
                    cairo_create: sym(cairo, c"cairo_create")?,
                    cairo_destroy: sym(cairo, c"cairo_destroy")?,
                    surface_destroy: sym(cairo, c"cairo_surface_destroy")?,
                    surface_flush: sym(cairo, c"cairo_surface_flush")?,
                    surface_status: sym(cairo, c"cairo_surface_status")?,
                    surface_data: sym(cairo, c"cairo_image_surface_get_data")?,
                    surface_stride: sym(cairo, c"cairo_image_surface_get_stride")?,
                    cairo_scale: sym(cairo, c"cairo_scale")?,
                    g_object_unref: sym(gobject, c"g_object_unref")?,
                    g_error_free: sym(glib, c"g_error_free")?,
                    lock: Mutex::new(()),
                })
            })()
        };
        if loaded.is_none() {
            unsafe {
                libc::dlclose(glib);
                libc::dlclose(gobject);
                libc::dlclose(cairo);
                libc::dlclose(rsvg);
            }
        }
        loaded
    }

    fn api() -> Option<&'static RsvgApi> {
        if std::env::var_os("ZXRAW_DISABLE_RSVG").is_some_and(|v| v == "1") {
            return None;
        }
        static API: OnceLock<Option<RsvgApi>> = OnceLock::new();
        API.get_or_init(load_api).as_ref()
    }

    pub(crate) fn render(bytes: &[u8], size: u32) -> Option<RgbaImage> {
        let api = api()?;
        let _guard = api.lock.lock();
        unsafe {
            let mut gerr: *mut c_void = std::ptr::null_mut();
            let handle = (api.new_from_data)(bytes.as_ptr(), bytes.len(), &mut gerr);
            if !gerr.is_null() {
                (api.g_error_free)(gerr);
            }
            if handle.is_null() {
                return None;
            }
            struct HandleGuard(*mut c_void, FnGObjectUnref);
            impl Drop for HandleGuard {
                fn drop(&mut self) {
                    unsafe { (self.1)(self.0) };
                }
            }
            let _hguard = HandleGuard(handle, api.g_object_unref);

            let mut iw = 0.0f64;
            let mut ih = 0.0f64;
            let mut have_dims = false;
            if let Some(f) = api.get_intrinsic_size
                && f(handle, &mut iw, &mut ih) != 0
                && iw.is_finite()
                && ih.is_finite()
                && iw > 0.0
                && ih > 0.0
            {
                have_dims = true;
            }
            if !have_dims
                && let Some(f) = api.get_dimensions
            {
                let mut dim = RsvgDimensionData::default();
                f(handle, &mut dim);
                if dim.width > 0 && dim.height > 0 {
                    iw = dim.width as f64;
                    ih = dim.height as f64;
                    have_dims = true;
                }
            }
            if !have_dims {
                iw = size as f64;
                ih = size as f64;
            }

            let long = iw.max(ih);
            let scale = size as f64 / long;
            let tw = ((iw * scale).round() as u32).clamp(1, size);
            let th = ((ih * scale).round() as u32).clamp(1, size);

            let surface = (api.surface_create)(CAIRO_FORMAT_ARGB32, tw as c_int, th as c_int);
            if surface.is_null() || (api.surface_status)(surface) != 0 {
                if !surface.is_null() {
                    (api.surface_destroy)(surface);
                }
                return None;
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
                return None;
            }
            struct CrGuard(*mut c_void, FnCairoDestroy);
            impl Drop for CrGuard {
                fn drop(&mut self) {
                    unsafe { (self.1)(self.0) };
                }
            }
            let _cguard = CrGuard(cr, api.cairo_destroy);

            let rendered = if let Some(render_doc) = api.render_document {
                let vp = RsvgRectangle {
                    x: 0.0,
                    y: 0.0,
                    width: tw as f64,
                    height: th as f64,
                };
                let mut rerr: *mut c_void = std::ptr::null_mut();
                let ok = render_doc(handle, cr, &vp, &mut rerr) != 0;
                if !rerr.is_null() {
                    (api.g_error_free)(rerr);
                }
                ok
            } else if let Some(render_cairo) = api.render_cairo {
                (api.cairo_scale)(cr, tw as f64 / iw, th as f64 / ih);
                render_cairo(handle, cr) != 0
            } else {
                false
            };
            if !rendered {
                return None;
            }
            (api.surface_flush)(surface);
            let stride = (api.surface_stride)(surface);
            let data = (api.surface_data)(surface);
            if data.is_null() || stride <= 0 {
                return None;
            }
            let stride = stride as usize;
            let buf = std::slice::from_raw_parts(data, stride.checked_mul(th as usize)?);
            cairo_argb32_to_rgba(buf, stride, tw, th)
        }
    }
}

/// Renders an SVG file to an RGBA thumbnail.
pub fn render_svg_thumbnail(path: &Path, size: u32, _limits: &DecodeLimits) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let f = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut bytes = Vec::new();
    f.take(MAX_SVG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| MediaError::io(path, e))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_SVG_BYTES {
        return Err(MediaError::corrupt("SVG file empty or exceeds 16 MiB cap"));
    }
    render_svg_bytes(&bytes, size)
}

/// Renders raw SVG XML bytes (from a `.svg` file or inline `<svg>` in HTML).
pub(crate) fn render_svg_bytes(bytes: &[u8], size: u32) -> Result<RgbaImage> {
    let size = size.clamp(16, 4096);
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    if !head.to_ascii_lowercase().contains("<svg") {
        return Err(MediaError::corrupt("not a valid SVG document"));
    }

    #[cfg(target_os = "linux")]
    if let Some(img) = rsvg_dl::render(bytes, size) {
        return Ok(img);
    }

    render_svg_pure_rust(bytes, size)
}

/// Pure-Rust SVG fallback rasterizer (Windows & minimal Linux without `librsvg`).
/// Parses `viewBox`/`width`/`height` and basic vector primitives (`rect`, `circle`,
/// `ellipse`, `line`, `polyline`, `polygon`, `path`, `text`).
fn render_svg_pure_rust(bytes: &[u8], size: u32) -> Result<RgbaImage> {
    let mut reader = XmlReader::from_reader(bytes);
    reader.config_mut().trim_text(true);

    let mut vb: Option<(f32, f32, f32, f32)> = None;
    let mut attr_w: Option<f32> = None;
    let mut attr_h: Option<f32> = None;

    enum Shape {
        Rect {
            x: f32,
            y: f32,
            w: f32,
            h: f32,
            rx: f32,
            fill: Option<Rgba>,
            stroke: Option<(Rgba, f32)>,
        },
        Circle {
            cx: f32,
            cy: f32,
            r: f32,
            fill: Option<Rgba>,
            stroke: Option<(Rgba, f32)>,
        },
        Ellipse {
            cx: f32,
            cy: f32,
            rx: f32,
            ry: f32,
            fill: Option<Rgba>,
        },
        Line {
            x1: f32,
            y1: f32,
            x2: f32,
            y2: f32,
            stroke: Rgba,
            width: f32,
        },
        Poly {
            pts: Vec<(f32, f32)>,
            closed: bool,
            fill: Option<Rgba>,
            stroke: Option<(Rgba, f32)>,
        },
    }

    let mut shapes: Vec<Shape> = Vec::new();
    let mut buf = Vec::new();
    let mut group_stack: Vec<(Option<Rgba>, f32, f32)> = vec![(Some(Rgba::rgb(24, 24, 28)), 0.0, 0.0)];

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(ev @ (XmlEvent::Start(_) | XmlEvent::Empty(_))) => {
                let (e, is_start) = match ev {
                    XmlEvent::Start(ref s) => (s, true),
                    XmlEvent::Empty(ref s) => (s, false),
                    _ => unreachable!(),
                };
                let name_bytes = e.name();
                let tag = local_xml_name(name_bytes.as_ref());
                let mut attrs: Vec<(String, String)> = Vec::new();
                for a in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(a.key.as_ref()).to_ascii_lowercase();
                    let v = a.normalized_value(XmlVersion::Implicit1_0).map(|s| s.into_owned()).unwrap_or_default();
                    attrs.push((k, v));
                }
                let get = |k: &str| -> Option<&str> {
                    attrs.iter().find(|(ak, _)| ak == k).map(|(_, v)| v.as_str())
                };
                let style_str = get("style").unwrap_or("");
                let get_style_or = |k: &str| -> Option<String> {
                    if let Some(sv) = css_inline_prop(style_str, k) {
                        return Some(sv.to_string());
                    }
                    get(k).map(|s| s.to_string())
                };

                let (parent_fill, mut tx, mut ty) =
                    *group_stack.last().unwrap_or(&(Some(Rgba::rgb(24, 24, 28)), 0.0, 0.0));
                if let Some(tr) = get("transform") {
                    let (dx, dy) = parse_svg_translate(tr);
                    tx += dx;
                    ty += dy;
                }

                let opacity = get_style_or("opacity")
                    .and_then(|s| s.trim().parse::<f32>().ok())
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                let fill = match get_style_or("fill").as_deref() {
                    Some(s) if s.eq_ignore_ascii_case("none") => None,
                    Some(s) if s.trim().starts_with("url(") => Some(Rgba::rgb(74, 130, 210)),
                    Some(s) => parse_css_color(s).map(|c| apply_opacity(c, opacity)),
                    None => parent_fill.map(|c| apply_opacity(c, opacity)),
                };
                let stroke = get_style_or("stroke")
                    .filter(|s| !s.eq_ignore_ascii_case("none"))
                    .and_then(|s| parse_css_color(&s))
                    .map(|c| {
                        let sw = get_style_or("stroke-width")
                            .and_then(|v| parse_svg_len(&v))
                            .unwrap_or(1.0);
                        (apply_opacity(c, opacity), sw)
                    });

                match tag.as_str() {
                    "svg" => {
                        if let Some(v) = get("viewbox") {
                            let nums: Vec<f32> = v
                                .split(|ch: char| ch.is_whitespace() || ch == ',')
                                .filter_map(|t| t.parse::<f32>().ok())
                                .collect();
                            if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                                vb = Some((nums[0], nums[1], nums[2], nums[3]));
                            }
                        }
                        if let Some(w) = get("width").and_then(parse_svg_len)
                            && w > 0.0
                        {
                            attr_w = Some(w);
                        }
                        if let Some(h) = get("height").and_then(parse_svg_len)
                            && h > 0.0
                        {
                            attr_h = Some(h);
                        }
                    }
                    "g" if is_start => {
                        group_stack.push((fill, tx, ty));
                    }
                    "rect" => {
                        let x = get("x").and_then(parse_svg_len).unwrap_or(0.0) + tx;
                        let y = get("y").and_then(parse_svg_len).unwrap_or(0.0) + ty;
                        let w = get("width").and_then(parse_svg_len).unwrap_or(0.0);
                        let h = get("height").and_then(parse_svg_len).unwrap_or(0.0);
                        let rx = get("rx")
                            .or_else(|| get("ry"))
                            .and_then(parse_svg_len)
                            .unwrap_or(0.0);
                        if w > 0.0 && h > 0.0 {
                            shapes.push(Shape::Rect {
                                x,
                                y,
                                w,
                                h,
                                rx,
                                fill,
                                stroke,
                            });
                        }
                    }
                    "circle" => {
                        let cx = get("cx").and_then(parse_svg_len).unwrap_or(0.0) + tx;
                        let cy = get("cy").and_then(parse_svg_len).unwrap_or(0.0) + ty;
                        let r = get("r").and_then(parse_svg_len).unwrap_or(0.0);
                        if r > 0.0 {
                            shapes.push(Shape::Circle {
                                cx,
                                cy,
                                r,
                                fill,
                                stroke,
                            });
                        }
                    }
                    "ellipse" => {
                        let cx = get("cx").and_then(parse_svg_len).unwrap_or(0.0) + tx;
                        let cy = get("cy").and_then(parse_svg_len).unwrap_or(0.0) + ty;
                        let rx = get("rx").and_then(parse_svg_len).unwrap_or(0.0);
                        let ry = get("ry").and_then(parse_svg_len).unwrap_or(0.0);
                        if rx > 0.0 && ry > 0.0 {
                            shapes.push(Shape::Ellipse {
                                cx,
                                cy,
                                rx,
                                ry,
                                fill,
                            });
                        }
                    }
                    "line" => {
                        let x1 = get("x1").and_then(parse_svg_len).unwrap_or(0.0) + tx;
                        let y1 = get("y1").and_then(parse_svg_len).unwrap_or(0.0) + ty;
                        let x2 = get("x2").and_then(parse_svg_len).unwrap_or(0.0) + tx;
                        let y2 = get("y2").and_then(parse_svg_len).unwrap_or(0.0) + ty;
                        if let Some((sc, sw)) = stroke {
                            shapes.push(Shape::Line {
                                x1,
                                y1,
                                x2,
                                y2,
                                stroke: sc,
                                width: sw,
                            });
                        }
                    }
                    "polygon" | "polyline" => {
                        if let Some(pstr) = get("points") {
                            let pts: Vec<(f32, f32)> = parse_svg_points(pstr)
                                .into_iter()
                                .map(|(px, py)| (px + tx, py + ty))
                                .collect();
                            if pts.len() >= 2 {
                                shapes.push(Shape::Poly {
                                    pts,
                                    closed: tag == "polygon",
                                    fill: if tag == "polygon" { fill } else { None },
                                    stroke,
                                });
                            }
                        }
                    }
                    "path" => {
                        if let Some(d) = get("d") {
                            let (pts, closed) = parse_svg_path_basic(d);
                            if pts.len() >= 2 {
                                let pts = pts.into_iter().map(|(px, py)| (px + tx, py + ty)).collect();
                                shapes.push(Shape::Poly {
                                    pts,
                                    closed,
                                    fill,
                                    stroke,
                                });
                            }
                        }
                    }
                    _ => {}
                }
                if shapes.len() >= 1024 {
                    break;
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                if local_xml_name(e.name().as_ref()) == "g" && group_stack.len() > 1 {
                    group_stack.pop();
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let (vx, vy, vw, vh) = match (vb, attr_w, attr_h) {
        (Some(v), _, _) => v,
        (None, Some(w), Some(h)) => (0.0, 0.0, w, h),
        (None, Some(w), None) => (0.0, 0.0, w, w),
        (None, None, Some(h)) => (0.0, 0.0, h, h),
        (None, None, None) => (0.0, 0.0, 256.0, 256.0),
    };
    let long = vw.max(vh).max(1.0);
    let scale = size as f32 / long;
    let tw = ((vw * scale).round() as u32).clamp(16, size);
    let th = ((vh * scale).round() as u32).clamp(16, size);

    let mut c = Canvas::new(tw, th, Rgba(0, 0, 0, 0));
    let sx = tw as f32 / vw.max(1.0);
    let sy = th as f32 / vh.max(1.0);
    let avg_s = (sx + sy) * 0.5;

    for shape in &shapes {
        match shape {
            Shape::Rect {
                x,
                y,
                w,
                h,
                rx,
                fill,
                stroke,
            } => {
                let px = ((*x - vx) * sx).round() as i32;
                let py = ((*y - vy) * sy).round() as i32;
                let pw = (*w * sx).round().max(1.0) as i32;
                let ph = (*h * sy).round().max(1.0) as i32;
                let pr = (*rx * avg_s).round() as i32;
                if let Some(fc) = fill {
                    c.fill_rounded_rect(px, py, pw, ph, pr, *fc);
                }
                if let Some((sc, sw)) = stroke {
                    c.stroke_rect(px, py, pw, ph, (*sw * avg_s).round().max(1.0) as i32, *sc);
                }
            }
            Shape::Circle {
                cx,
                cy,
                r,
                fill,
                stroke,
            } => {
                let pcx = (*cx - vx) * sx;
                let pcy = (*cy - vy) * sy;
                let pr = *r * avg_s;
                if let Some(fc) = fill {
                    c.fill_circle(pcx, pcy, pr, *fc);
                }
                if let Some((sc, sw)) = stroke {
                    let steps = 28;
                    let lw = (*sw * avg_s).max(1.0);
                    for i in 0..steps {
                        let a0 = (i as f32 / steps as f32) * std::f32::consts::TAU;
                        let a1 = ((i + 1) as f32 / steps as f32) * std::f32::consts::TAU;
                        c.draw_line(
                            pcx + pr * a0.cos(),
                            pcy + pr * a0.sin(),
                            pcx + pr * a1.cos(),
                            pcy + pr * a1.sin(),
                            lw,
                            *sc,
                        );
                    }
                }
            }
            Shape::Ellipse {
                cx,
                cy,
                rx,
                ry,
                fill,
            } => {
                if let Some(fc) = fill {
                    c.fill_ellipse((*cx - vx) * sx, (*cy - vy) * sy, *rx * sx, *ry * sy, *fc);
                }
            }
            Shape::Line {
                x1,
                y1,
                x2,
                y2,
                stroke,
                width,
            } => {
                c.draw_line(
                    (*x1 - vx) * sx,
                    (*y1 - vy) * sy,
                    (*x2 - vx) * sx,
                    (*y2 - vy) * sy,
                    (*width * avg_s).max(1.0),
                    *stroke,
                );
            }
            Shape::Poly {
                pts,
                closed,
                fill,
                stroke,
            } => {
                let mapped: Vec<(f32, f32)> =
                    pts.iter().map(|&(px, py)| ((px - vx) * sx, (py - vy) * sy)).collect();
                if let Some(fc) = fill
                    && mapped.len() >= 3
                {
                    c.fill_polygon(&mapped, *fc);
                }
                if let Some((sc, sw)) = stroke {
                    let lw = (*sw * avg_s).max(1.0);
                    for pair in mapped.windows(2) {
                        c.draw_line(pair[0].0, pair[0].1, pair[1].0, pair[1].1, lw, *sc);
                    }
                    if *closed && mapped.len() >= 3 {
                        let first = mapped[0];
                        let last = *mapped.last().unwrap();
                        c.draw_line(last.0, last.1, first.0, first.1, lw, *sc);
                    }
                }
            }
        }
    }

    if shapes.is_empty() {
        // Fallback clean vector badge if SVG used only unsupported complex primitives.
        c.fill_rounded_rect(4, 4, tw as i32 - 8, th as i32 - 8, 6, Rgba::rgb(245, 247, 250));
        c.stroke_rect(4, 4, tw as i32 - 8, th as i32 - 8, 1, Rgba::rgb(200, 206, 216));
        c.draw_text((tw as i32 / 2) - 18, (th as i32 / 2) - 7, "SVG", 2, 48, Rgba::rgb(70, 82, 102));
    }

    Ok(c.into_image())
}

fn apply_opacity(c: Rgba, op: f32) -> Rgba {
    c.with_alpha(((c.3 as f32) * op).round() as u8)
}

fn parse_svg_len(s: &str) -> Option<f32> {
    let trimmed = s.trim();
    let num: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))
        .collect();
    num.parse::<f32>().ok().filter(|v| v.is_finite())
}

fn parse_svg_translate(tr: &str) -> (f32, f32) {
    let lower = tr.to_ascii_lowercase();
    let Some(idx) = lower.find("translate(") else {
        return (0.0, 0.0);
    };
    let rest = &tr[idx + 10..];
    let Some(end) = rest.find(')') else {
        return (0.0, 0.0);
    };
    let nums: Vec<f32> = rest[..end]
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter_map(|t| t.parse::<f32>().ok())
        .collect();
    match nums.as_slice() {
        [x, y, ..] => (*x, *y),
        [x] => (*x, 0.0),
        _ => (0.0, 0.0),
    }
}

fn parse_svg_points(s: &str) -> Vec<(f32, f32)> {
    let nums: Vec<f32> = s
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter_map(|t| t.parse::<f32>().ok())
        .collect();
    nums.chunks_exact(2).map(|p| (p[0], p[1])).collect()
}

fn parse_svg_path_basic(d: &str) -> (Vec<(f32, f32)>, bool) {
    let mut pts = Vec::new();
    let mut closed = false;
    let mut chars = d.chars().peekable();
    let mut cmd = 'M';
    let mut cx = 0.0f32;
    let mut cy = 0.0f32;
    let mut sx = 0.0f32;
    let mut sy = 0.0f32;

    let read_num = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| -> Option<f32> {
        while it
            .peek()
            .is_some_and(|c| c.is_whitespace() || *c == ',')
        {
            it.next();
        }
        let mut tok = String::new();
        if it.peek().is_some_and(|c| *c == '+' || *c == '-') {
            tok.push(it.next().unwrap());
        }
        let mut has_dot = false;
        while let Some(&c) = it.peek() {
            if c.is_ascii_digit() {
                tok.push(it.next().unwrap());
            } else if c == '.' && !has_dot {
                has_dot = true;
                tok.push(it.next().unwrap());
            } else {
                break;
            }
        }
        tok.parse::<f32>().ok()
    };

    let mut steps = 0usize;
    while let Some(&ch) = chars.peek() {
        steps += 1;
        if steps > 4096 || pts.len() > 1024 {
            break;
        }
        if ch.is_whitespace() || ch == ',' {
            chars.next();
            continue;
        }
        if ch.is_ascii_alphabetic() {
            cmd = chars.next().unwrap();
            if cmd == 'Z' || cmd == 'z' {
                closed = true;
                cx = sx;
                cy = sy;
            }
            continue;
        }
        match cmd {
            'M' | 'L' => {
                let (Some(x), Some(y)) = (read_num(&mut chars), read_num(&mut chars)) else {
                    break;
                };
                cx = x;
                cy = y;
                if cmd == 'M' {
                    sx = x;
                    sy = y;
                    cmd = 'L';
                }
                pts.push((cx, cy));
            }
            'm' | 'l' => {
                let (Some(dx), Some(dy)) = (read_num(&mut chars), read_num(&mut chars)) else {
                    break;
                };
                cx += dx;
                cy += dy;
                if cmd == 'm' {
                    sx = cx;
                    sy = cy;
                    cmd = 'l';
                }
                pts.push((cx, cy));
            }
            'H' => {
                let Some(x) = read_num(&mut chars) else { break };
                cx = x;
                pts.push((cx, cy));
            }
            'h' => {
                let Some(dx) = read_num(&mut chars) else { break };
                cx += dx;
                pts.push((cx, cy));
            }
            'V' => {
                let Some(y) = read_num(&mut chars) else { break };
                cy = y;
                pts.push((cx, cy));
            }
            'v' => {
                let Some(dy) = read_num(&mut chars) else { break };
                cy += dy;
                pts.push((cx, cy));
            }
            'C' => {
                let (Some(_), Some(_), Some(_), Some(_), Some(x), Some(y)) = (
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                ) else {
                    break;
                };
                cx = x;
                cy = y;
                pts.push((cx, cy));
            }
            'c' => {
                let (Some(_), Some(_), Some(_), Some(_), Some(dx), Some(dy)) = (
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                ) else {
                    break;
                };
                cx += dx;
                cy += dy;
                pts.push((cx, cy));
            }
            'Q' | 'S' => {
                let (Some(_), Some(_), Some(x), Some(y)) = (
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                ) else {
                    break;
                };
                cx = x;
                cy = y;
                pts.push((cx, cy));
            }
            'q' | 's' => {
                let (Some(_), Some(_), Some(dx), Some(dy)) = (
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                    read_num(&mut chars),
                ) else {
                    break;
                };
                cx += dx;
                cy += dy;
                pts.push((cx, cy));
            }
            _ => {
                if read_num(&mut chars).is_none() {
                    chars.next();
                }
            }
        }
    }
    (pts, closed)
}

pub(crate) fn css_inline_prop<'a>(style: &'a str, prop: &str) -> Option<&'a str> {
    for decl in style.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(prop) {
            let val = v.trim();
            let val = val.strip_suffix("!important").map(str::trim).unwrap_or(val);
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// Parses hex (`#rgb`, `#rrggbb`, `#rrggbbaa`), `rgb(...)`, `rgba(...)`, `hsl(...)`, and
/// common named CSS colors.
pub(crate) fn parse_css_color(raw: &str) -> Option<Rgba> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("transparent") {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        let bytes = hex.as_bytes();
        let hex_digit = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        let pair = |a: u8, b: u8| -> Option<u8> { Some((hex_digit(a)? << 4) | hex_digit(b)?) };
        return match bytes.len() {
            3 => Some(Rgba::rgb(
                pair(bytes[0], bytes[0])?,
                pair(bytes[1], bytes[1])?,
                pair(bytes[2], bytes[2])?,
            )),
            4 => Some(Rgba(
                pair(bytes[0], bytes[0])?,
                pair(bytes[1], bytes[1])?,
                pair(bytes[2], bytes[2])?,
                pair(bytes[3], bytes[3])?,
            )),
            6 => Some(Rgba::rgb(
                pair(bytes[0], bytes[1])?,
                pair(bytes[2], bytes[3])?,
                pair(bytes[4], bytes[5])?,
            )),
            8 => Some(Rgba(
                pair(bytes[0], bytes[1])?,
                pair(bytes[2], bytes[3])?,
                pair(bytes[4], bytes[5])?,
                pair(bytes[6], bytes[7])?,
            )),
            _ => None,
        };
    }
    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .or_else(|| lower.strip_prefix("rgba("))
        .and_then(|r| r.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .collect();
        if parts.len() >= 3 {
            let parse_ch = |t: &str| -> Option<u8> {
                if let Some(pct) = t.strip_suffix('%') {
                    let v = pct.parse::<f32>().ok()?;
                    Some((v * 2.55).round().clamp(0.0, 255.0) as u8)
                } else {
                    Some(t.parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8)
                }
            };
            let a = parts
                .get(3)
                .and_then(|t| t.parse::<f32>().ok())
                .map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8)
                .unwrap_or(255);
            return Some(Rgba(parse_ch(parts[0])?, parse_ch(parts[1])?, parse_ch(parts[2])?, a));
        }
    }
    if let Some(inner) = lower
        .strip_prefix("hsl(")
        .or_else(|| lower.strip_prefix("hsla("))
        .and_then(|r| r.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .collect();
        if parts.len() >= 3 {
            let h = parts[0].trim_end_matches("deg").parse::<f32>().ok()? % 360.0;
            let sat = parts[1].trim_end_matches('%').parse::<f32>().ok()? / 100.0;
            let lig = parts[2].trim_end_matches('%').parse::<f32>().ok()? / 100.0;
            let (r, g, b) = hsl_to_rgb(h, sat.clamp(0.0, 1.0), lig.clamp(0.0, 1.0));
            return Some(Rgba::rgb(r, g, b));
        }
    }
    match lower.as_str() {
        "white" => Some(Rgba::rgb(255, 255, 255)),
        "black" => Some(Rgba::rgb(0, 0, 0)),
        "red" => Some(Rgba::rgb(220, 38, 38)),
        "green" => Some(Rgba::rgb(22, 163, 74)),
        "blue" => Some(Rgba::rgb(37, 99, 235)),
        "yellow" => Some(Rgba::rgb(234, 179, 8)),
        "orange" => Some(Rgba::rgb(249, 115, 22)),
        "purple" => Some(Rgba::rgb(147, 51, 234)),
        "cyan" | "aqua" => Some(Rgba::rgb(6, 182, 212)),
        "teal" => Some(Rgba::rgb(13, 148, 136)),
        "navy" => Some(Rgba::rgb(30, 58, 138)),
        "gray" | "grey" => Some(Rgba::rgb(128, 128, 128)),
        "lightgray" | "lightgrey" => Some(Rgba::rgb(211, 211, 211)),
        "darkgray" | "darkgrey" => Some(Rgba::rgb(82, 82, 91)),
        "silver" => Some(Rgba::rgb(192, 192, 192)),
        "gold" => Some(Rgba::rgb(217, 170, 32)),
        "coral" => Some(Rgba::rgb(255, 127, 80)),
        "crimson" => Some(Rgba::rgb(220, 20, 60)),
        "indigo" => Some(Rgba::rgb(79, 70, 229)),
        "pink" => Some(Rgba::rgb(236, 72, 153)),
        "brown" => Some(Rgba::rgb(139, 69, 19)),
        "ivory" => Some(Rgba::rgb(255, 255, 240)),
        "beige" => Some(Rgba::rgb(245, 245, 220)),
        "whitesmoke" => Some(Rgba::rgb(245, 245, 245)),
        "slategray" | "slategrey" => Some(Rgba::rgb(100, 116, 139)),
        _ => None,
    }
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let h = if h < 0.0 { h + 360.0 } else { h };
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match h as u32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

// ---------------------------------------------------------------------------
// ICO thumbnail renderer (selects largest / highest-BPP entry)
// ---------------------------------------------------------------------------

pub fn render_ico_thumbnail(path: &Path, size: u32, limits: &DecodeLimits) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let f = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut bytes = Vec::new();
    f.take(MAX_ICO_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| MediaError::io(path, e))?;
    if bytes.len() < 6 || bytes.len() as u64 > MAX_ICO_BYTES {
        return Err(MediaError::corrupt("ICO empty, truncated, or exceeds cap"));
    }

    // Parse ICONDIR header to pick the highest-resolution / highest-BPP entry.
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if reserved == 0 && (kind == 1 || kind == 2) && count > 0 && count <= 256 {
        let mut best: Option<(u64, usize, usize, usize)> = None; // (score, idx, offset, len)
        for i in 0..count {
            let base = 6 + i * 16;
            if base + 16 > bytes.len() {
                break;
            }
            let w = if bytes[base] == 0 { 256u64 } else { bytes[base] as u64 };
            let h = if bytes[base + 1] == 0 { 256u64 } else { bytes[base + 1] as u64 };
            let bpp = u16::from_le_bytes([bytes[base + 6], bytes[base + 7]]) as u64;
            let len = u32::from_le_bytes([
                bytes[base + 8],
                bytes[base + 9],
                bytes[base + 10],
                bytes[base + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                bytes[base + 12],
                bytes[base + 13],
                bytes[base + 14],
                bytes[base + 15],
            ]) as usize;
            if len == 0 || offset.checked_add(len).is_none_or(|end| end > bytes.len()) {
                continue;
            }
            let score = w * h * 64 + bpp;
            if best.is_none_or(|b| score > b.0) {
                best = Some((score, i, offset, len));
            }
        }
        if let Some((_, idx, offset, len)) = best {
            let payload = &bytes[offset..offset + len];
            if payload.starts_with(b"\x89PNG\r\n\x1a\n")
                && let Ok(img) = decode_image_bytes(payload, Some(image::ImageFormat::Png), size, limits)
            {
                return Ok(img);
            }
            // Synthesize a 1-entry ICO containing just the best frame so `image`'s ICO
            // decoder decodes our chosen highest-res frame.
            let mut single = Vec::with_capacity(22 + len);
            single.extend_from_slice(&[0, 0, kind as u8, 0, 1, 0]);
            let entry_base = 6 + idx * 16;
            single.extend_from_slice(&bytes[entry_base..entry_base + 12]);
            single.extend_from_slice(&22u32.to_le_bytes());
            single.extend_from_slice(payload);
            if let Ok(img) = decode_image_bytes(&single, Some(image::ImageFormat::Ico), size, limits) {
                return Ok(img);
            }
        }
    }

    // Fallback: let `image` decode directly.
    decode_image_bytes(&bytes, Some(image::ImageFormat::Ico), size, limits)
}

// ---------------------------------------------------------------------------
// PSD embedded JPEG thumbnail extractor (8BIM resource ID 1036 / 1033)
// ---------------------------------------------------------------------------

pub fn render_psd_thumbnail(path: &Path, size: u32, limits: &DecodeLimits) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let mut f = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut hdr = [0u8; 26];
    f.read_exact(&mut hdr).map_err(|e| MediaError::io(path, e))?;
    if &hdr[0..4] != b"8BPS" {
        return Err(MediaError::corrupt("not a valid PSD file"));
    }
    let version = u16::from_be_bytes([hdr[4], hdr[5]]);
    if version != 1 && version != 2 {
        return Err(MediaError::corrupt("unsupported PSD version"));
    }

    // Skip Color Mode Data section.
    let mut len_buf = [0u8; 4];
    f.read_exact(&mut len_buf).map_err(|e| MediaError::io(path, e))?;
    let color_len = u32::from_be_bytes(len_buf) as u64;
    if color_len > 64 * 1024 * 1024 {
        return Err(MediaError::corrupt("PSD color mode section too large"));
    }
    f.seek(SeekFrom::Current(color_len as i64))
        .map_err(|e| MediaError::io(path, e))?;

    // Read Image Resources section (bounded).
    f.read_exact(&mut len_buf).map_err(|e| MediaError::io(path, e))?;
    let res_len = u32::from_be_bytes(len_buf) as usize;
    if res_len == 0 || res_len > MAX_PSD_RESOURCES_BYTES {
        return Err(MediaError::Missing("PSD embedded thumbnail"));
    }
    let mut res = vec![0u8; res_len];
    f.read_exact(&mut res).map_err(|e| MediaError::io(path, e))?;

    let mut pos = 0usize;
    let mut blocks = 0usize;
    while pos + 12 <= res.len() && blocks < 1024 {
        blocks += 1;
        if &res[pos..pos + 4] != b"8BIM" {
            break;
        }
        let id = u16::from_be_bytes([res[pos + 4], res[pos + 5]]);
        pos += 6;
        // Pascal string name padded to even length.
        let name_len = res[pos] as usize;
        let name_total = (1 + name_len + 1) & !1;
        pos = pos.checked_add(name_total).ok_or_else(|| MediaError::corrupt("PSD overflow"))?;
        if pos + 4 > res.len() {
            break;
        }
        let data_len = u32::from_be_bytes([res[pos], res[pos + 1], res[pos + 2], res[pos + 3]]) as usize;
        pos += 4;
        if pos.checked_add(data_len).is_none_or(|e| e > res.len()) {
            break;
        }
        let data = &res[pos..pos + data_len];
        if (id == 1036 || id == 1033) && data.len() > 28 {
            let fmt = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            if fmt == 1 {
                // kJpegRGB (1036) or kJpegBGR (1033).
                let jpeg = &data[28..];
                let (mut img, _, _) = decode_jpeg_scaled(jpeg, Some(size), limits)?;
                if id == 1033 {
                    for px in img.pixels_mut() {
                        px.0.swap(0, 2);
                    }
                }
                return Ok(img);
            }
        }
        let padded = (data_len + 1) & !1;
        pos = pos.saturating_add(padded);
    }

    Err(MediaError::Missing("PSD embedded thumbnail"))
}

// ---------------------------------------------------------------------------
// Safe ZIP helper (bomb-proof bounded entry reads)
// ---------------------------------------------------------------------------

fn read_zip_entry_capped<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    index: usize,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let entry = zip
        .by_index(index)
        .map_err(|e| MediaError::corrupt(format!("zip entry error: {e}")))?;
    if entry.size() > max_bytes {
        return Err(MediaError::OutputTooLarge {
            what: "zip entry",
            limit: max_bytes as usize,
        });
    }
    let mut out = Vec::with_capacity((entry.size() as usize).min(64 * 1024));
    entry
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| MediaError::corrupt(format!("zip read error: {e}")))?;
    if out.len() as u64 > max_bytes {
        return Err(MediaError::OutputTooLarge {
            what: "zip entry",
            limit: max_bytes as usize,
        });
    }
    Ok(out)
}

fn find_zip_entry_ci<R: Read + Seek>(zip: &zip::ZipArchive<R>, target: &str) -> Option<usize> {
    let limit = zip.len().min(MAX_ZIP_ENTRIES_SCAN);
    for i in 0..limit {
        if let Some(Ok(name)) = zip.name_for_index(i)
            && name.eq_ignore_ascii_case(target)
        {
            return Some(i);
        }
    }
    None
}

fn decode_image_bytes(
    bytes: &[u8],
    forced: Option<image::ImageFormat>,
    size: u32,
    limits: &DecodeLimits,
) -> Result<RgbaImage> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let (img, _, _) = decode_jpeg_scaled(bytes, Some(size), limits)?;
        return Ok(img);
    }
    let mut reader = ImageReader::new(Cursor::new(bytes));
    if let Some(f) = forced {
        reader.set_format(f);
    } else {
        reader = reader
            .with_guessed_format()
            .map_err(|e| MediaError::Decode(e.to_string()))?;
    }
    let mut lim = Limits::default();
    lim.max_image_width = Some(65_535);
    lim.max_image_height = Some(65_535);
    lim.max_alloc = Some(limits.max_alloc_bytes);
    reader.limits(lim);
    let dec = reader.into_decoder()?;
    let (w, h) = image::ImageDecoder::dimensions(&dec);
    if w == 0 || h == 0 || (w as u64 * h as u64) > limits.max_input_pixels {
        return Err(MediaError::TooLarge {
            width: w,
            height: h,
            limit: limits.max_input_pixels,
        });
    }
    let img = DynamicImage::from_decoder(dec)?;
    Ok(fit(img, size))
}

fn is_raster_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
        || lower.ends_with(".bmp")
}

// ---------------------------------------------------------------------------
// Office documents (.docx, .pptx, .xlsx, .odt, .ods, .odp)
// ---------------------------------------------------------------------------

pub fn render_office_thumbnail(
    path: &Path,
    ext: &str,
    size: u32,
    limits: &DecodeLimits,
) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let file = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| MediaError::corrupt(format!("invalid office archive: {e}")))?;

    // 1. Instant embedded thumbnail if present.
    for thumb_path in [
        "docProps/thumbnail.jpeg",
        "docProps/thumbnail.jpg",
        "docProps/thumbnail.png",
        "Thumbnails/thumbnail.png",
        "Thumbnails/thumbnail.jpeg",
        "Thumbnails/thumbnail.jpg",
    ] {
        if let Some(idx) = find_zip_entry_ci(&zip, thumb_path)
            && let Ok(bytes) = read_zip_entry_capped(&mut zip, idx, MAX_ZIP_THUMB_BYTES)
            && let Ok(img) = decode_image_bytes(&bytes, None, size, limits)
        {
            return Ok(img);
        }
    }

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Document");

    match ext {
        "xlsx" => {
            let rows = parse_xlsx_top_rows(&mut zip);
            Ok(render_spreadsheet_grid(size, stem, "XLSX", &rows))
        }
        "ods" => {
            let rows = parse_ods_top_rows(&mut zip);
            Ok(render_spreadsheet_grid(size, stem, "ODS", &rows))
        }
        "pptx" | "odp" => {
            // Try first embedded media image; else render slide 1 text.
            if let Some(img) = extract_first_zip_image(&mut zip, &["ppt/media/", "pictures/"], size, limits) {
                return Ok(img);
            }
            let lines = if ext == "pptx" {
                extract_xml_text_from_zip(&mut zip, "ppt/slides/slide1.xml", "t", 16)
            } else {
                extract_xml_text_from_zip(&mut zip, "content.xml", "p", 16)
            };
            let title = lines.first().map(|s| s.as_str()).unwrap_or(stem);
            let body = if lines.len() > 1 { &lines[1..] } else { &[] };
            Ok(render_document_page(
                size,
                Rgba::rgb(198, 78, 42),
                &ext.to_ascii_uppercase(),
                title,
                body,
                None,
                None,
            ))
        }
        _ => {
            // .docx / .odt
            let lines = if ext == "docx" {
                extract_docx_paragraphs(&mut zip, 18)
            } else {
                extract_xml_text_from_zip(&mut zip, "content.xml", "p", 18)
            };
            let embedded =
                extract_first_zip_image(&mut zip, &["word/media/", "pictures/"], size, limits);
            if lines.is_empty()
                && let Some(img) = embedded
            {
                return Ok(img);
            }
            let title = lines.first().map(|s| s.as_str()).unwrap_or(stem);
            let body = if lines.len() > 1 { &lines[1..] } else { &[] };
            Ok(render_document_page(
                size,
                Rgba::rgb(43, 87, 154),
                &ext.to_ascii_uppercase(),
                title,
                body,
                None,
                embedded.as_ref(),
            ))
        }
    }
}

fn extract_first_zip_image<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    prefixes: &[&str],
    size: u32,
    limits: &DecodeLimits,
) -> Option<RgbaImage> {
    let limit = zip.len().min(MAX_ZIP_ENTRIES_SCAN);
    let mut best_idx: Option<(usize, u64)> = None;
    for i in 0..limit {
        let Some(Ok(name)) = zip.name_for_index(i) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !prefixes.iter().any(|p| lower.starts_with(p)) || !is_raster_image_name(&lower) {
            continue;
        }
        if let Ok(entry) = zip.by_index(i) {
            let sz = entry.size();
            if sz > 128 && sz <= MAX_ZIP_THUMB_BYTES && best_idx.is_none_or(|b| sz > b.1) {
                best_idx = Some((i, sz));
            }
        }
    }
    let (idx, _) = best_idx?;
    let bytes = read_zip_entry_capped(zip, idx, MAX_ZIP_THUMB_BYTES).ok()?;
    decode_image_bytes(&bytes, None, size, limits).ok()
}

fn extract_docx_paragraphs<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    max_paras: usize,
) -> Vec<String> {
    let Some(idx) = find_zip_entry_ci(zip, "word/document.xml") else {
        return Vec::new();
    };
    let Ok(bytes) = read_zip_entry_capped(zip, idx, MAX_ZIP_XML_BYTES) else {
        return Vec::new();
    };
    let mut reader = XmlReader::from_reader(bytes.as_slice());
    let mut buf = Vec::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut cur = String::new();
    let mut out = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "p" => {
                    in_p = true;
                    cur.clear();
                }
                "t" if in_p => in_t = true,
                _ => {}
            },
            Ok(XmlEvent::Text(ref t)) if in_t => {
                if let Ok(s) = t.decode() {
                    cur.push_str(&s);
                }
            }
            Ok(XmlEvent::End(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "t" => in_t = false,
                "p" => {
                    in_p = false;
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.chars().take(120).collect());
                        if out.len() >= max_paras {
                            break;
                        }
                    }
                }
                _ => {}
            },
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn extract_xml_text_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    entry_name: &str,
    text_tag: &str,
    max_lines: usize,
) -> Vec<String> {
    let Some(idx) = find_zip_entry_ci(zip, entry_name) else {
        return Vec::new();
    };
    let Ok(bytes) = read_zip_entry_capped(zip, idx, MAX_ZIP_XML_BYTES) else {
        return Vec::new();
    };
    let mut reader = XmlReader::from_reader(bytes.as_slice());
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut cur = String::new();
    let mut out = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                if local_xml_name(e.name().as_ref()) == text_tag {
                    depth += 1;
                    if depth == 1 {
                        cur.clear();
                    }
                }
            }
            Ok(XmlEvent::Text(ref t)) if depth > 0 => {
                if let Ok(s) = t.decode() {
                    cur.push_str(&s);
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                if local_xml_name(e.name().as_ref()) == text_tag && depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        let trimmed = cur.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.chars().take(120).collect());
                            if out.len() >= max_lines {
                                break;
                            }
                        }
                    }
                }
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn parse_xlsx_top_rows<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Vec<Vec<String>> {
    // 1. Shared strings table (optional).
    let mut shared: Vec<String> = Vec::new();
    if let Some(idx) = find_zip_entry_ci(zip, "xl/sharedStrings.xml")
        && let Ok(bytes) = read_zip_entry_capped(zip, idx, MAX_ZIP_XML_BYTES)
    {
        let mut reader = XmlReader::from_reader(bytes.as_slice());
        let mut buf = Vec::new();
        let mut in_si = false;
        let mut in_t = false;
        let mut cur = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                    "si" => {
                        in_si = true;
                        cur.clear();
                    }
                    "t" if in_si => in_t = true,
                    _ => {}
                },
                Ok(XmlEvent::Text(ref t)) if in_t => {
                    if let Ok(s) = t.decode() {
                        cur.push_str(&s);
                    }
                }
                Ok(XmlEvent::End(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                    "t" => in_t = false,
                    "si" => {
                        in_si = false;
                        shared.push(cur.chars().take(64).collect());
                        if shared.len() >= 4096 {
                            break;
                        }
                    }
                    _ => {}
                },
                Ok(XmlEvent::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    // 2. First worksheet.
    let sheet_idx = find_zip_entry_ci(zip, "xl/worksheets/sheet1.xml").or_else(|| {
        let limit = zip.len().min(MAX_ZIP_ENTRIES_SCAN);
        (0..limit).find(|&i| {
            zip.name_for_index(i).and_then(std::result::Result::ok).is_some_and(|n| {
                let l = n.to_ascii_lowercase();
                l.starts_with("xl/worksheets/sheet") && l.ends_with(".xml")
            })
        })
    });
    let Some(sheet_idx) = sheet_idx else {
        return Vec::new();
    };
    let Ok(bytes) = read_zip_entry_capped(zip, sheet_idx, MAX_ZIP_XML_BYTES) else {
        return Vec::new();
    };

    let mut reader = XmlReader::from_reader(bytes.as_slice());
    let mut buf = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cell_type = String::new();
    let mut cell_col: Option<usize> = None;
    let mut cell_has_ref = false;
    let mut in_v = false;
    let mut in_t = false;
    let mut cell_text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "row" => {
                    cur_row.clear();
                }
                "c" => {
                    cell_type.clear();
                    cell_col = None;
                    cell_has_ref = false;
                    cell_text.clear();
                    for a in e.attributes().flatten() {
                        let k = local_xml_name(a.key.as_ref());
                        if let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0) {
                            if k == "t" {
                                cell_type = v.into_owned();
                            } else if k == "r" {
                                cell_has_ref = true;
                                cell_col = parse_xlsx_col_index(&v);
                            }
                        }
                    }
                }
                "v" => in_v = true,
                "t" => in_t = true,
                _ => {}
            },
            Ok(XmlEvent::Text(ref t)) if in_v || in_t => {
                if let Ok(s) = t.decode() {
                    cell_text.push_str(&s);
                }
            }
            Ok(XmlEvent::End(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "v" => in_v = false,
                "t" => in_t = false,
                "c" => {
                    let resolved = if cell_type == "s" {
                        cell_text
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared.get(i))
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        cell_text.trim().chars().take(32).collect()
                    };
                    if let Some(col) = cell_col {
                        if col < 8 {
                            if cur_row.len() <= col {
                                cur_row.resize(col + 1, String::new());
                            }
                            cur_row[col] = resolved;
                        }
                    } else if !cell_has_ref && cur_row.len() < 8 {
                        cur_row.push(resolved);
                    }
                }
                "row" => {
                    rows.push(std::mem::take(&mut cur_row));
                    if rows.len() >= 18 {
                        break;
                    }
                }
                _ => {}
            },
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    rows
}

fn parse_xlsx_col_index(cell_ref: &str) -> Option<usize> {
    let mut col = 0usize;
    let mut any = false;
    for b in cell_ref.bytes() {
        if b.is_ascii_alphabetic() {
            any = true;
            let digit = (b.to_ascii_uppercase() - b'A') as usize + 1;
            col = col.checked_mul(26)?.checked_add(digit)?;
            if col > 8 {
                return None;
            }
        } else {
            break;
        }
    }
    any.then(|| col - 1)
}

fn parse_ods_top_rows<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> Vec<Vec<String>> {
    let Some(idx) = find_zip_entry_ci(zip, "content.xml") else {
        return Vec::new();
    };
    let Ok(bytes) = read_zip_entry_capped(zip, idx, MAX_ZIP_XML_BYTES) else {
        return Vec::new();
    };
    let mut reader = XmlReader::from_reader(bytes.as_slice());
    let mut buf = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut in_cell = false;
    let mut in_p = false;
    let mut cur_cell = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "table-row" => cur_row.clear(),
                "table-cell" => {
                    in_cell = true;
                    cur_cell.clear();
                }
                "p" if in_cell => in_p = true,
                _ => {}
            },
            Ok(XmlEvent::Text(ref t)) if in_p => {
                if let Ok(s) = t.decode() {
                    cur_cell.push_str(&s);
                }
            }
            Ok(XmlEvent::End(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "p" => in_p = false,
                "table-cell" => {
                    in_cell = false;
                    if cur_row.len() < 8 {
                        cur_row.push(cur_cell.trim().chars().take(32).collect());
                    }
                }
                "table-row" => {
                    if cur_row.iter().any(|c| !c.is_empty()) {
                        rows.push(std::mem::take(&mut cur_row));
                        if rows.len() >= 18 {
                            break;
                        }
                    }
                }
                _ => {}
            },
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    rows
}

// ---------------------------------------------------------------------------
// EPUB cover extractor
// ---------------------------------------------------------------------------

pub fn render_epub_thumbnail(path: &Path, size: u32, limits: &DecodeLimits) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let file = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| MediaError::corrupt(format!("invalid EPUB archive: {e}")))?;

    let mut opf_title: Option<String> = None;
    let mut opf_creator: Option<String> = None;

    // 1. Find OPF path via META-INF/container.xml.
    let opf_path = find_zip_entry_ci(&zip, "META-INF/container.xml")
        .and_then(|idx| read_zip_entry_capped(&mut zip, idx, 256 * 1024).ok())
        .and_then(|bytes| parse_epub_rootfile(&bytes));

    if let Some(opf_path) = opf_path
        && let Some(idx) = find_zip_entry_ci(&zip, &opf_path)
        && let Ok(bytes) = read_zip_entry_capped(&mut zip, idx, MAX_ZIP_XML_BYTES)
    {
        let meta = parse_epub_opf(&bytes);
        opf_title = meta.title;
        opf_creator = meta.creator;
        let opf_dir = opf_path
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or("");
        for href in meta.cover_hrefs {
            if let Some(resolved) = join_zip_rel(opf_dir, &href)
                && let Some(cidx) = find_zip_entry_ci(&zip, &resolved)
                && let Ok(img_bytes) = read_zip_entry_capped(&mut zip, cidx, MAX_ZIP_THUMB_BYTES)
                && let Ok(img) = decode_image_bytes(&img_bytes, None, size, limits)
            {
                return Ok(img);
            }
        }
    }

    // 2. Fallback: look for a zip entry whose name includes "cover" and is an image.
    let limit = zip.len().min(MAX_ZIP_ENTRIES_SCAN);
    let mut cover_pick: Option<(usize, u64)> = None;
    let mut any_img: Option<(usize, u64)> = None;
    for i in 0..limit {
        let Some(Ok(name)) = zip.name_for_index(i) else {
            continue;
        };
        if !is_raster_image_name(&name) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let Ok(entry) = zip.by_index(i) else {
            continue;
        };
        let sz = entry.size();
        if sz < 256 || sz > MAX_ZIP_THUMB_BYTES {
            continue;
        }
        if lower.contains("cover") && cover_pick.is_none_or(|b| sz > b.1) {
            cover_pick = Some((i, sz));
        } else if any_img.is_none_or(|b| sz > b.1) {
            any_img = Some((i, sz));
        }
    }
    if let Some((idx, _)) = cover_pick.or(any_img)
        && let Ok(img_bytes) = read_zip_entry_capped(&mut zip, idx, MAX_ZIP_THUMB_BYTES)
        && let Ok(img) = decode_image_bytes(&img_bytes, None, size, limits)
    {
        return Ok(img);
    }

    // 3. Fallback: crisp book cover page with title/author.
    let title = opf_title
        .as_deref()
        .or_else(|| path.file_stem().and_then(|s| s.to_str()))
        .unwrap_or("Book");
    let body: Vec<String> = opf_creator.into_iter().collect();
    Ok(render_document_page(
        size,
        Rgba::rgb(96, 76, 146),
        "EPUB",
        title,
        &body,
        None,
        None,
    ))
}

fn parse_epub_rootfile(bytes: &[u8]) -> Option<String> {
    let mut reader = XmlReader::from_reader(bytes);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) | Ok(XmlEvent::Empty(ref e)) => {
                if local_xml_name(e.name().as_ref()) == "rootfile" {
                    for a in e.attributes().flatten() {
                        if local_xml_name(a.key.as_ref()) == "full-path"
                            && let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0)
                        {
                            return Some(v.into_owned());
                        }
                    }
                }
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

struct EpubOpfMeta {
    title: Option<String>,
    creator: Option<String>,
    cover_hrefs: Vec<String>,
}

fn parse_epub_opf(bytes: &[u8]) -> EpubOpfMeta {
    let mut reader = XmlReader::from_reader(bytes);
    let mut buf = Vec::new();
    let mut cover_id: Option<String> = None;
    let mut items: Vec<(String, String, String)> = Vec::new(); // (id, href, properties)
    let mut in_title = false;
    let mut in_creator = false;
    let mut title = None;
    let mut creator = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) | Ok(XmlEvent::Empty(ref e)) => {
                let tag = local_xml_name(e.name().as_ref());
                match tag.as_str() {
                    "title" => in_title = true,
                    "creator" => in_creator = true,
                    "meta" => {
                        let mut name = String::new();
                        let mut content = String::new();
                        for a in e.attributes().flatten() {
                            let k = local_xml_name(a.key.as_ref());
                            if let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0) {
                                if k == "name" {
                                    name = v.into_owned();
                                } else if k == "content" {
                                    content = v.into_owned();
                                }
                            }
                        }
                        if name.eq_ignore_ascii_case("cover") && !content.is_empty() {
                            cover_id = Some(content);
                        }
                    }
                    "item" => {
                        let mut id = String::new();
                        let mut href = String::new();
                        let mut props = String::new();
                        for a in e.attributes().flatten() {
                            let k = local_xml_name(a.key.as_ref());
                            if let Ok(v) = a.normalized_value(XmlVersion::Implicit1_0) {
                                match k.as_str() {
                                    "id" => id = v.into_owned(),
                                    "href" => href = v.into_owned(),
                                    "properties" => props = v.into_owned(),
                                    _ => {}
                                }
                            }
                        }
                        if !href.is_empty() {
                            items.push((id, href, props));
                        }
                    }
                    _ => {}
                }
            }
            Ok(XmlEvent::Text(ref t)) => {
                if let Ok(s) = t.decode() {
                    let s = s.trim();
                    if !s.is_empty() {
                        if in_title && title.is_none() {
                            title = Some(s.to_string());
                        } else if in_creator && creator.is_none() {
                            creator = Some(s.to_string());
                        }
                    }
                }
            }
            Ok(XmlEvent::End(ref e)) => match local_xml_name(e.name().as_ref()).as_str() {
                "title" => in_title = false,
                "creator" => in_creator = false,
                _ => {}
            },
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let mut cover_hrefs = Vec::new();
    for (_, href, props) in &items {
        if props.split_whitespace().any(|p| p == "cover-image") {
            cover_hrefs.push(href.clone());
        }
    }
    if let Some(cid) = cover_id {
        for (id, href, _) in &items {
            if id == &cid && !cover_hrefs.contains(href) {
                cover_hrefs.push(href.clone());
            }
        }
    }
    EpubOpfMeta {
        title,
        creator,
        cover_hrefs,
    }
}

/// Safely joins an archive-relative path without allowing `..` traversal.
fn join_zip_rel(dir: &str, href: &str) -> Option<String> {
    let clean = href.split('#').next().unwrap_or(href).split('?').next().unwrap_or(href);
    let mut parts: Vec<&str> = if dir.is_empty() {
        Vec::new()
    } else {
        dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in clean.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

// ---------------------------------------------------------------------------
// APK launcher icon extractor
// ---------------------------------------------------------------------------

pub fn render_apk_thumbnail(path: &Path, size: u32, limits: &DecodeLimits) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let file = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| MediaError::corrupt(format!("invalid APK archive: {e}")))?;

    let limit = zip.len().min(MAX_ZIP_ENTRIES_SCAN);
    let mut candidates: Vec<(i32, u64, usize)> = Vec::new();
    for i in 0..limit {
        let Some(Ok(name)) = zip.name_for_index(i) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with(".png") || lower.ends_with(".webp")) || lower.ends_with(".9.png") {
            continue;
        }
        let is_res = lower.starts_with("res/mipmap") || lower.starts_with("res/drawable");
        let base = lower.rsplit('/').next().unwrap_or("");
        let is_launcher = base.contains("ic_launcher")
            || base.contains("app_icon")
            || base == "icon.png"
            || base == "icon.webp";
        if !is_res && !is_launcher {
            continue;
        }
        let Ok(entry) = zip.by_index(i) else {
            continue;
        };
        let sz = entry.size();
        if sz == 0 || sz > MAX_ZIP_THUMB_BYTES {
            continue;
        }
        let mut score = 0i32;
        if is_launcher {
            score += 1000;
            if base.starts_with("ic_launcher.") || base.starts_with("ic_launcher_round.") {
                score += 200;
            }
            if base.contains("foreground") {
                score += 120;
            }
            if base.contains("background") {
                score -= 400;
            }
        }
        if lower.contains("xxxhdpi") {
            score += 500;
        } else if lower.contains("xxhdpi") {
            score += 400;
        } else if lower.contains("xhdpi") {
            score += 300;
        } else if lower.contains("hdpi") {
            score += 200;
        } else if lower.contains("mdpi") {
            score += 100;
        }
        if lower.starts_with("res/mipmap") {
            score += 50;
        }
        candidates.push((score, sz, i));
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, idx) in candidates.into_iter().take(6) {
        if let Ok(bytes) = read_zip_entry_capped(&mut zip, idx, MAX_ZIP_THUMB_BYTES)
            && let Ok(img) = decode_image_bytes(&bytes, None, size, limits)
        {
            return Ok(img);
        }
    }

    Err(MediaError::Missing("APK launcher icon"))
}

// ---------------------------------------------------------------------------
// AutoCAD DWG embedded thumbnail extractor (PNG / BMP DIB in AcDb:Preview)
// ---------------------------------------------------------------------------

const DWG_PREVIEW_SENTINEL: [u8; 16] = [
    0x1F, 0x25, 0x6D, 0x07, 0xD4, 0x36, 0x28, 0x28, 0x9D, 0x57, 0xCA, 0x3F, 0x9D, 0x44, 0x10, 0x2B,
];
const MAX_DWG_PREVIEW_BYTES: usize = 8 * 1024 * 1024;
const MAX_DWG_SENTINEL_SCAN: u64 = 4 * 1024 * 1024;

/// Extracts the embedded preview image (PNG or BMP DIB) from an AutoCAD `.dwg` file.
pub fn render_dwg_thumbnail(path: &Path, size: u32, limits: &DecodeLimits) -> Result<RgbaImage> {
    if !forge_core::cloud::background_read_allowed(path) {
        return Err(MediaError::OnlineOnly);
    }
    let mut file = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let file_len = file
        .metadata()
        .map_err(|e| MediaError::io(path, e))?
        .len();
    if file_len < 64 {
        return Err(MediaError::corrupt("DWG file too short"));
    }

    let mut header = [0u8; 64];
    file.read_exact(&mut header)
        .map_err(|e| MediaError::io(path, e))?;
    if !header.starts_with(b"AC10") {
        return Err(MediaError::corrupt("not an AutoCAD DWG file"));
    }

    // Standard header pointers to the AcDb:Preview sentinel:
    // - R13/R14/2000 (AC1012..AC1015): u32 LE at offset 13
    // - 2004+ (AC1018..AC1032): u32 LE at offset 0x20 (32)
    let mut candidate_offsets = Vec::with_capacity(2);
    let off_r2000 = u32::from_le_bytes([header[13], header[14], header[15], header[16]]) as u64;
    let off_r2004 = u32::from_le_bytes([header[32], header[33], header[34], header[35]]) as u64;
    if &header[..6] <= b"AC1015".as_slice() {
        if off_r2000 >= 64 && off_r2000 < file_len {
            candidate_offsets.push(off_r2000);
        }
        if off_r2004 >= 64 && off_r2004 < file_len && off_r2004 != off_r2000 {
            candidate_offsets.push(off_r2004);
        }
    } else {
        if off_r2004 >= 64 && off_r2004 < file_len {
            candidate_offsets.push(off_r2004);
        }
        if off_r2000 >= 64 && off_r2000 < file_len && off_r2000 != off_r2004 {
            candidate_offsets.push(off_r2000);
        }
    }

    let mut sentinel_pos = None;
    for off in candidate_offsets {
        let mut probe = [0u8; 16];
        if file.seek(SeekFrom::Start(off)).is_ok()
            && file.read_exact(&mut probe).is_ok()
            && probe == DWG_PREVIEW_SENTINEL
        {
            sentinel_pos = Some(off);
            break;
        }
    }

    // Fallback: bounded scan of the first 4 MiB for the 16-byte AcDb:Preview sentinel.
    if sentinel_pos.is_none() && file.seek(SeekFrom::Start(0)).is_ok() {
        let scan_len = file_len.min(MAX_DWG_SENTINEL_SCAN) as usize;
        let mut buf = Vec::with_capacity(scan_len);
        if (&mut file).take(scan_len as u64).read_to_end(&mut buf).is_ok()
            && let Some(idx) = buf
                .windows(DWG_PREVIEW_SENTINEL.len())
                .position(|w| w == DWG_PREVIEW_SENTINEL)
        {
            sentinel_pos = Some(idx as u64);
        }
    }

    let sentinel_pos = sentinel_pos.ok_or(MediaError::Missing("DWG embedded preview"))?;
    let dir_start = sentinel_pos
        .checked_add(DWG_PREVIEW_SENTINEL.len() as u64)
        .ok_or(MediaError::corrupt("DWG preview offset overflow"))?;
    file.seek(SeekFrom::Start(dir_start))
        .map_err(|e| MediaError::io(path, e))?;

    let mut meta = [0u8; 5];
    file.read_exact(&mut meta)
        .map_err(|e| MediaError::io(path, e))?;
    let count = (meta[4] as usize).min(16);
    if count == 0 {
        return Err(MediaError::Missing("DWG embedded preview"));
    }

    // Each directory entry is 9 bytes: code (u8), start offset (u32 LE), size (u32 LE).
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let mut rec = [0u8; 9];
        if file.read_exact(&mut rec).is_err() {
            break;
        }
        let code = rec[0];
        let start = u32::from_le_bytes([rec[1], rec[2], rec[3], rec[4]]) as u64;
        let len = u32::from_le_bytes([rec[5], rec[6], rec[7], rec[8]]) as usize;
        if (code == 6 || code == 2) && len > 0 && len <= MAX_DWG_PREVIEW_BYTES {
            entries.push((code, start, len));
        }
    }

    // Prefer PNG (code 6) over BMP DIB (code 2).
    entries.sort_by_key(|&(code, _, _)| if code == 6 { 0 } else { 1 });

    for (code, start, len) in entries {
        if start.saturating_add(len as u64) > file_len {
            continue;
        }
        if file.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut data = vec![0u8; len];
        if file.read_exact(&mut data).is_err() {
            continue;
        }
        let decoded = match code {
            6 => decode_image_bytes(&data, Some(image::ImageFormat::Png), size, limits),
            2 => {
                if let Some(bmp) = wrap_dib_as_bmp(&data) {
                    decode_image_bytes(&bmp, Some(image::ImageFormat::Bmp), size, limits)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        if let Ok(img) = decoded {
            return Ok(img);
        }
    }

    Err(MediaError::Missing("DWG embedded preview"))
}

/// Prepends a 14-byte `BITMAPFILEHEADER` to a raw Windows DIB (`BITMAPINFOHEADER` + pixels)
/// so standard BMP decoders can decode DWG code-2 previews.
fn wrap_dib_as_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let bi_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
    if bi_size < 40 || bi_size as usize > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);
    let palette_entries: u32 = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 {
        1u32.checked_shl(bit_count as u32)?
    } else {
        0
    };
    let mask_bytes: u32 = if bi_size == 40 && compression == 3 { 12 } else { 0 };
    let palette_bytes = palette_entries.checked_mul(4)?;
    let off_bits = 14u32
        .checked_add(bi_size)?
        .checked_add(mask_bytes)?
        .checked_add(palette_bytes)?;
    let total_size = 14u32.checked_add(u32::try_from(dib.len()).ok()?)?;

    let mut out = Vec::with_capacity(total_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&total_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&off_bits.to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}

fn local_xml_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let local = s.rsplit_once(':').map(|(_, l)| l).unwrap_or(&s);
    local.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_rust_svg_fallback_renders_primitives_and_aspect() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100">
            <rect x="0" y="0" width="200" height="100" rx="8" fill="#1d4ed8"/>
            <circle cx="50" cy="50" r="25" fill="#ffffff"/>
            <polygon points="120,20 180,50 120,80" fill="#f59e0b"/>
        </svg>"##;
        let img = render_svg_pure_rust(svg, 200).unwrap();
        assert_eq!(img.dimensions(), (200, 100));
        // Inside the white circle at (50, 50).
        let c = img.get_pixel(50, 50).0;
        assert!(c[0] > 240 && c[1] > 240 && c[2] > 240 && c[3] == 255);
        // Inside the blue background near (10, 50).
        let b = img.get_pixel(10, 50).0;
        assert!(b[2] > 180 && b[0] < 60 && b[3] == 255);
    }

    #[test]
    fn join_zip_rel_blocks_parent_escape() {
        assert_eq!(join_zip_rel("OEBPS", "images/cover.png").as_deref(), Some("OEBPS/images/cover.png"));
        assert_eq!(join_zip_rel("OEBPS/text", "../images/cover.png").as_deref(), Some("OEBPS/images/cover.png"));
        assert_eq!(join_zip_rel("OEBPS", "../../etc/passwd"), None);
    }

    #[test]
    fn svg_huge_rect_coords_and_stroke_do_not_overflow() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100">
            <rect x="10" y="0" width="1e12" height="100" stroke="blue" stroke-width="1e10" fill="red"/>
            <rect x="10" y="0" width="1e12" height="100" rx="1e9" fill="green"/>
        </svg>"##;
        let img = render_svg_pure_rust(svg, 200).unwrap();
        assert_eq!(img.dimensions(), (200, 100));
    }

    #[test]
    fn xlsx_col_index_rejects_overflow_and_wide_columns() {
        assert_eq!(parse_xlsx_col_index("A1"), Some(0));
        assert_eq!(parse_xlsx_col_index("H99"), Some(7));
        assert_eq!(parse_xlsx_col_index("I1"), None);
        assert_eq!(parse_xlsx_col_index("AAAAAAAAAAAAAAA1"), None);

        // End-to-end worksheet XML with an overflowing column ref must not panic.
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            std::io::Write::write_all(
                &mut z,
                br#"<?xml version="1.0"?><worksheet><sheetData><row r="1"><c r="A1"><v>ok</v></c><c r="AAAAAAAAAAAAAAA1"><v>overflow</v></c></row></sheetData></worksheet>"#,
            )
            .unwrap();
            z.finish().unwrap();
        }
        buf.set_position(0);
        let mut archive = zip::ZipArchive::new(buf).unwrap();
        let rows = parse_xlsx_top_rows(&mut archive);
        assert_eq!(rows, vec![vec!["ok".to_string()]]);
    }

    #[test]
    fn dwg_extracts_embedded_png_and_bmp_dib_previews() {
        let dir = tempfile::tempdir().unwrap();

        // Build a tiny 4x4 red PNG and a tiny 4x4 green BMP (then strip its 14-byte file header to get a DIB).
        let red_img = RgbaImage::from_pixel(4, 4, image::Rgba([220, 40, 40, 255]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(red_img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        let green_img = RgbaImage::from_pixel(4, 4, image::Rgba([40, 200, 60, 255]));
        let mut bmp_bytes = Vec::new();
        DynamicImage::ImageRgba8(green_img)
            .write_to(&mut Cursor::new(&mut bmp_bytes), image::ImageFormat::Bmp)
            .unwrap();
        let dib_bytes = &bmp_bytes[14..];

        // Case 1: AC1032 (2018+) DWG with PNG preview (code 6) pointed to by header[0x20..0x24].
        let sentinel_off: u32 = 128;
        let payload_off: u32 = sentinel_off + 16 + 5 + 9;
        let mut dwg_png = vec![0u8; payload_off as usize];
        dwg_png[..6].copy_from_slice(b"AC1032");
        dwg_png[32..36].copy_from_slice(&sentinel_off.to_le_bytes());
        let p = sentinel_off as usize;
        dwg_png[p..p + 16].copy_from_slice(&DWG_PREVIEW_SENTINEL);
        dwg_png[p + 16..p + 20].copy_from_slice(&(5u32 + 9 + png_bytes.len() as u32).to_le_bytes());
        dwg_png[p + 20] = 1; // 1 image entry
        dwg_png[p + 21] = 6; // PNG
        dwg_png[p + 22..p + 26].copy_from_slice(&payload_off.to_le_bytes());
        dwg_png[p + 26..p + 30].copy_from_slice(&(png_bytes.len() as u32).to_le_bytes());
        dwg_png.extend_from_slice(&png_bytes);

        let png_path = dir.path().join("plan_png.dwg");
        std::fs::write(&png_path, &dwg_png).unwrap();
        let out_png = render_dwg_thumbnail(&png_path, 128, &DecodeLimits::default()).unwrap();
        assert_eq!(out_png.dimensions(), (4, 4));
        assert!(out_png.get_pixel(2, 2).0[0] > 200);

        // Case 2: AC1015 (2000) DWG with BMP DIB preview (code 2) pointed to by header[13..17].
        let mut dwg_bmp = vec![0u8; payload_off as usize];
        dwg_bmp[..6].copy_from_slice(b"AC1015");
        dwg_bmp[13..17].copy_from_slice(&sentinel_off.to_le_bytes());
        dwg_bmp[p..p + 16].copy_from_slice(&DWG_PREVIEW_SENTINEL);
        dwg_bmp[p + 16..p + 20].copy_from_slice(&(5u32 + 9 + dib_bytes.len() as u32).to_le_bytes());
        dwg_bmp[p + 20] = 1;
        dwg_bmp[p + 21] = 2; // BMP DIB
        dwg_bmp[p + 22..p + 26].copy_from_slice(&payload_off.to_le_bytes());
        dwg_bmp[p + 26..p + 30].copy_from_slice(&(dib_bytes.len() as u32).to_le_bytes());
        dwg_bmp.extend_from_slice(dib_bytes);

        let bmp_path = dir.path().join("plan_bmp.dwg");
        std::fs::write(&bmp_path, &dwg_bmp).unwrap();
        let out_bmp = render_dwg_thumbnail(&bmp_path, 128, &DecodeLimits::default()).unwrap();
        assert_eq!(out_bmp.dimensions(), (4, 4));
        assert!(out_bmp.get_pixel(2, 2).0[1] > 180);
    }
}
