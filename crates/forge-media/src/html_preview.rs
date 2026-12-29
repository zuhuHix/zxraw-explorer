//! Fast, 100% offline pure-Rust HTML visual preview renderer.
//!
//! Safety guarantees:
//! * ZERO network requests, ZERO JavaScript execution, ZERO subprocesses.
//! * Strict input byte cap (2 MiB) and element/block caps (< 5–15 ms typical).
//! * Embedded `<img src="data:image/*">` and inline `<svg>` are decoded under `DecodeLimits`.
//! * Relative `<img src="...">` paths are strictly confined to the HTML file's own
//!   directory (canonicalized prefix check, rejecting `..`, absolute paths, schemes, and
//!   online-only cloud placeholders).

use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Component, Path};

use forge_jobs::CancelToken;
use image::{DynamicImage, ImageReader, Limits, RgbaImage};

use crate::doc_preview::{Canvas, Rgba, css_inline_prop, parse_css_color, render_svg_bytes};
use crate::error::{MediaError, Result};
use crate::thumbs::{DecodeLimits, decode_jpeg_scaled, fit, fit_rgba};

const MAX_HTML_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LOCAL_IMG_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DATA_URI_BYTES: usize = 2 * 1024 * 1024;
const MAX_BLOCKS: usize = 36;

#[derive(Debug, Clone)]
struct PageTheme {
    bg: Rgba,
    surface: Rgba,
    border: Rgba,
    text: Rgba,
    muted: Rgba,
    accent: Rgba,
    header_bg: Option<Rgba>,
    header_fg: Option<Rgba>,
}

impl PageTheme {
    fn light() -> Self {
        Self {
            bg: Rgba::rgb(255, 255, 255),
            surface: Rgba::rgb(245, 246, 249),
            border: Rgba::rgb(220, 224, 232),
            text: Rgba::rgb(24, 27, 34),
            muted: Rgba::rgb(104, 112, 126),
            accent: Rgba::rgb(37, 99, 235),
            header_bg: None,
            header_fg: None,
        }
    }

    fn dark() -> Self {
        Self {
            bg: Rgba::rgb(17, 19, 24),
            surface: Rgba::rgb(27, 31, 40),
            border: Rgba::rgb(48, 54, 68),
            text: Rgba::rgb(236, 240, 246),
            muted: Rgba::rgb(148, 158, 174),
            accent: Rgba::rgb(78, 148, 246),
            header_bg: None,
            header_fg: None,
        }
    }

    fn adapt_to_bg(&mut self, bg: Rgba) {
        self.bg = bg;
        if bg.is_dark() {
            self.surface = bg.blend(Rgba::rgb(255, 255, 255), 0.08);
            self.border = bg.blend(Rgba::rgb(255, 255, 255), 0.16);
            if self.text.is_dark() {
                self.text = Rgba::rgb(236, 240, 246);
            }
            self.muted = self.text.blend(bg, 0.42);
        } else {
            self.surface = bg.blend(Rgba::rgb(0, 0, 0), 0.04);
            self.border = bg.blend(Rgba::rgb(0, 0, 0), 0.12);
            if !self.text.is_dark() {
                self.text = Rgba::rgb(24, 27, 34);
            }
            self.muted = self.text.blend(bg, 0.45);
        }
    }
}

enum Block {
    Header {
        brand: String,
        links: Vec<String>,
        bg: Option<Rgba>,
        fg: Option<Rgba>,
    },
    Heading {
        level: u8,
        text: String,
        color: Option<Rgba>,
    },
    Paragraph {
        text: String,
        color: Option<Rgba>,
    },
    List(Vec<String>),
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Code(String),
    Image(RgbaImage),
    CanvasViewport {
        is_3d: bool,
        label: String,
    },
}

struct ParsedHtml {
    title: String,
    theme: PageTheme,
    is_interactive_3d: bool,
    has_canvas: bool,
    blocks: Vec<Block>,
}

/// Renders an HTML file into a crisp miniature webpage RGBA thumbnail.
pub fn render_html_thumbnail(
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

    let f = File::open(path).map_err(|e| MediaError::io(path, e))?;
    let mut raw = Vec::new();
    f.take(MAX_HTML_BYTES)
        .read_to_end(&mut raw)
        .map_err(|e| MediaError::io(path, e))?;
    if raw.is_empty() {
        return Err(MediaError::corrupt("empty HTML file"));
    }
    if raw.iter().take(4096).any(|&b| b == 0) {
        return Err(MediaError::corrupt("binary file with HTML extension"));
    }
    let html = String::from_utf8_lossy(&raw);
    let base_dir = path.parent();
    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("HTML Document");

    let parsed = parse_html(&html, base_dir, fallback_title, limits);
    if let Some(c) = cancel {
        c.check()?;
    }
    Ok(rasterize_html(&parsed, size))
}

fn parse_html(
    html: &str,
    base_dir: Option<&Path>,
    fallback_title: &str,
    limits: &DecodeLimits,
) -> ParsedHtml {
    let mut theme = PageTheme::light();
    let mut title = String::new();
    let mut blocks: Vec<Block> = Vec::new();
    let mut has_canvas = false;
    let mut is_interactive_3d = false;
    let mut images_loaded = 0usize;

    // Quick scan for 3D / WebGL indicators (zero execution!).
    let mut sample_end = html.len().min(256 * 1024);
    while sample_end > 0 && !html.is_char_boundary(sample_end) {
        sample_end -= 1;
    }
    let sample = &html[..sample_end];
    let sample_lower = sample.to_ascii_lowercase();
    if sample_lower.contains("three.js")
        || sample_lower.contains("three.module")
        || sample_lower.contains("three.scene")
        || sample_lower.contains("three.webglrenderer")
        || sample_lower.contains("getcontext('webgl")
        || sample_lower.contains("getcontext(\"webgl")
        || sample_lower.contains("babylon")
        || sample_lower.contains("<a-scene")
    {
        is_interactive_3d = true;
    }

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let mut in_title = false;
    let mut in_header = false;
    let mut header_brand = String::new();
    let mut header_links: Vec<String> = Vec::new();
    let mut header_bg: Option<Rgba> = None;
    let mut header_fg: Option<Rgba> = None;

    let mut heading_level: Option<(u8, Option<Rgba>)> = None;
    let mut heading_text = String::new();
    let mut in_p = false;
    let mut p_color: Option<Rgba> = None;
    let mut p_text = String::new();
    let mut in_pre = false;
    let mut pre_text = String::new();
    let mut in_list = false;
    let mut in_li = false;
    let mut li_text = String::new();
    let mut list_items: Vec<String> = Vec::new();
    let mut in_table = false;
    let mut in_th = false;
    let mut in_td = false;
    let mut cell_text = String::new();
    let mut table_headers: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut in_a_in_header = false;
    let mut a_text = String::new();

    while i < len {
        if bytes[i] == b'<' {
            // Skip comments / doctype.
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            if html[i..].starts_with("<!") {
                if let Some(end) = html[i + 2..].find('>') {
                    i += 2 + end + 1;
                    continue;
                }
                break;
            }
            let Some(rel_end) = find_tag_end(&html[i + 1..]) else {
                break;
            };
            let tag_inner = &html[i + 1..i + 1 + rel_end];
            let tag_end_pos = i + 1 + rel_end + 1;
            let trimmed = tag_inner.trim();
            if trimmed.is_empty() {
                i = tag_end_pos;
                continue;
            }
            let closing = trimmed.starts_with('/');
            let body = if closing { &trimmed[1..] } else { trimmed };
            let self_closing = body.ends_with('/');
            let body = body.trim_end_matches('/').trim();
            let name_end = body
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(body.len());
            let tag = body[..name_end].to_ascii_lowercase();
            let attrs = &body[name_end..];

            // Raw-text elements: <script>, <style>, <svg>.
            if !closing && !self_closing && matches!(tag.as_str(), "script" | "style" | "svg") {
                let close_pat = format!("</{tag}");
                let rest = &html[tag_end_pos..];
                let inner_end = find_ascii_ci(rest, &close_pat);
                let (content, next_i) = match inner_end {
                    Some(pos) => {
                        let after = rest[pos..].find('>').map(|g| tag_end_pos + pos + g + 1).unwrap_or(len);
                        (&rest[..pos], after)
                    }
                    None => (rest, len),
                };
                if tag == "style" {
                    apply_css_rules(content, &mut theme);
                } else if tag == "svg" && images_loaded < 3 && blocks.len() < MAX_BLOCKS {
                    let full_svg = format!("<svg {attrs}>{content}</svg>");
                    if full_svg.len() <= 512 * 1024
                        && let Ok(img) = render_svg_bytes(full_svg.as_bytes(), 256)
                    {
                        blocks.push(Block::Image(img));
                        images_loaded += 1;
                    }
                }
                i = next_i;
                continue;
            }

            if !closing {
                let style = extract_attr(attrs, "style").unwrap_or_default();
                match tag.as_str() {
                    "html" | "body" => {
                        if let Some(bg) = css_inline_prop(&style, "background-color")
                            .or_else(|| css_inline_prop(&style, "background"))
                            .and_then(first_color_in_value)
                        {
                            theme.adapt_to_bg(bg);
                        }
                        if let Some(fg) = css_inline_prop(&style, "color").and_then(parse_css_color) {
                            theme.text = fg;
                            theme.muted = fg.blend(theme.bg, 0.42);
                        }
                    }
                    "title" => in_title = true,
                    "header" | "nav" if !in_header && blocks.len() < MAX_BLOCKS => {
                        in_header = true;
                        header_brand.clear();
                        header_links.clear();
                        header_bg = css_inline_prop(&style, "background-color")
                            .or_else(|| css_inline_prop(&style, "background"))
                            .and_then(first_color_in_value)
                            .or(theme.header_bg);
                        header_fg = css_inline_prop(&style, "color")
                            .and_then(parse_css_color)
                            .or(theme.header_fg);
                    }
                    "a" if in_header => {
                        in_a_in_header = true;
                        a_text.clear();
                    }
                    "h1" | "h2" | "h3" if !in_header && blocks.len() < MAX_BLOCKS => {
                        let lvl = tag.as_bytes()[1] - b'0';
                        let col = css_inline_prop(&style, "color").and_then(parse_css_color);
                        heading_level = Some((lvl, col));
                        heading_text.clear();
                    }
                    "p" if !in_header && !in_table && !in_list && blocks.len() < MAX_BLOCKS => {
                        in_p = true;
                        p_color = css_inline_prop(&style, "color").and_then(parse_css_color);
                        p_text.clear();
                    }
                    "pre" if blocks.len() < MAX_BLOCKS => {
                        in_pre = true;
                        pre_text.clear();
                    }
                    "ul" | "ol" if !in_header && !in_list && blocks.len() < MAX_BLOCKS => {
                        in_list = true;
                        list_items.clear();
                    }
                    "li" if in_list => {
                        in_li = true;
                        li_text.clear();
                    }
                    "table" if !in_table && blocks.len() < MAX_BLOCKS => {
                        in_table = true;
                        table_headers.clear();
                        table_rows.clear();
                        cur_row.clear();
                    }
                    "tr" if in_table => cur_row.clear(),
                    "th" if in_table => {
                        in_th = true;
                        cell_text.clear();
                    }
                    "td" if in_table => {
                        in_td = true;
                        cell_text.clear();
                    }
                    "canvas" | "a-scene" => {
                        has_canvas = true;
                        if tag == "a-scene" {
                            is_interactive_3d = true;
                        }
                        if blocks.len() < MAX_BLOCKS {
                            let label = extract_attr(attrs, "aria-label")
                                .or_else(|| extract_attr(attrs, "id"))
                                .unwrap_or_default();
                            blocks.push(Block::CanvasViewport {
                                is_3d: is_interactive_3d,
                                label,
                            });
                        }
                    }
                    "img" if images_loaded < 3 && blocks.len() < MAX_BLOCKS => {
                        if let Some(src) = extract_attr(attrs, "src")
                            && let Some(img) = load_safe_html_image(&src, base_dir, limits)
                        {
                            blocks.push(Block::Image(img));
                            images_loaded += 1;
                        }
                    }
                    _ => {}
                }
            } else {
                match tag.as_str() {
                    "title" => in_title = false,
                    "a" if in_header && in_a_in_header => {
                        in_a_in_header = false;
                        let t = collapse_ws(&decode_entities(&a_text));
                        if !t.is_empty() && header_links.len() < 5 {
                            header_links.push(t.chars().take(18).collect());
                        }
                    }
                    "header" | "nav" if in_header => {
                        in_header = false;
                        let brand = collapse_ws(&decode_entities(&header_brand));
                        if !brand.is_empty() || !header_links.is_empty() {
                            blocks.push(Block::Header {
                                brand: brand.chars().take(32).collect(),
                                links: std::mem::take(&mut header_links),
                                bg: header_bg,
                                fg: header_fg,
                            });
                        }
                    }
                    "h1" | "h2" | "h3" if heading_level.is_some() => {
                        let (level, color) = heading_level.take().unwrap();
                        let t = collapse_ws(&decode_entities(&heading_text));
                        if !t.is_empty() {
                            blocks.push(Block::Heading {
                                level,
                                text: t.chars().take(120).collect(),
                                color,
                            });
                        }
                    }
                    "p" if in_p => {
                        in_p = false;
                        let t = collapse_ws(&decode_entities(&p_text));
                        if !t.is_empty() {
                            blocks.push(Block::Paragraph {
                                text: t.chars().take(240).collect(),
                                color: p_color,
                            });
                        }
                    }
                    "pre" if in_pre => {
                        in_pre = false;
                        let t = collapse_ws(&decode_entities(&pre_text));
                        if !t.is_empty() {
                            blocks.push(Block::Code(t.chars().take(180).collect()));
                        }
                    }
                    "li" if in_li => {
                        in_li = false;
                        let t = collapse_ws(&decode_entities(&li_text));
                        if !t.is_empty() && list_items.len() < 6 {
                            list_items.push(t.chars().take(80).collect());
                        }
                    }
                    "ul" | "ol" if in_list => {
                        in_list = false;
                        if !list_items.is_empty() {
                            blocks.push(Block::List(std::mem::take(&mut list_items)));
                        }
                    }
                    "th" if in_th => {
                        in_th = false;
                        let t = collapse_ws(&decode_entities(&cell_text));
                        if table_headers.len() < 5 {
                            table_headers.push(t.chars().take(24).collect());
                        }
                    }
                    "td" if in_td => {
                        in_td = false;
                        let t = collapse_ws(&decode_entities(&cell_text));
                        if cur_row.len() < 5 {
                            cur_row.push(t.chars().take(24).collect());
                        }
                    }
                    "tr" if in_table => {
                        if !cur_row.is_empty() && table_rows.len() < 6 {
                            table_rows.push(std::mem::take(&mut cur_row));
                        }
                    }
                    "table" if in_table => {
                        in_table = false;
                        if !table_headers.is_empty() || !table_rows.is_empty() {
                            blocks.push(Block::Table {
                                headers: std::mem::take(&mut table_headers),
                                rows: std::mem::take(&mut table_rows),
                            });
                        }
                    }
                    _ => {}
                }
            }
            i = tag_end_pos;
        } else {
            let next_lt = html[i..].find('<').map(|p| i + p).unwrap_or(len);
            let txt = &html[i..next_lt];
            if in_title && title.len() < 160 {
                title.push_str(txt);
            } else if in_a_in_header && a_text.len() < 80 {
                a_text.push_str(txt);
            } else if in_header && header_brand.len() < 80 {
                header_brand.push_str(txt);
            } else if heading_level.is_some() && heading_text.len() < 200 {
                heading_text.push_str(txt);
            } else if in_p && p_text.len() < 320 {
                p_text.push_str(txt);
            } else if in_pre && pre_text.len() < 240 {
                pre_text.push_str(txt);
            } else if in_li && li_text.len() < 120 {
                li_text.push_str(txt);
            } else if (in_th || in_td) && cell_text.len() < 64 {
                cell_text.push_str(txt);
            }
            i = next_lt;
        }
    }

    let clean_title = collapse_ws(&decode_entities(&title));
    let final_title = if clean_title.is_empty() {
        fallback_title.to_string()
    } else {
        clean_title.chars().take(64).collect()
    };

    // If a WebGL/3D page creates its `<canvas>` dynamically in JS without a static tag,
    // still surface the interactive 3D viewport preview.
    if is_interactive_3d && !blocks.iter().any(|b| matches!(b, Block::CanvasViewport { .. })) {
        blocks.insert(
            0,
            Block::CanvasViewport {
                is_3d: true,
                label: final_title.clone(),
            },
        );
    }

    ParsedHtml {
        title: final_title,
        theme,
        is_interactive_3d,
        has_canvas,
        blocks,
    }
}

fn rasterize_html(page: &ParsedHtml, size: u32) -> RgbaImage {
    // Supersampled 4:3 webpage viewport for sharp anti-aliased typography and cards.
    let base_w = if size > 384 { 512 } else { 384 };
    let base_h = (base_w * 3) / 4;
    let w = base_w as i32;
    let h = base_h as i32;

    let t = &page.theme;
    let mut c = Canvas::new(base_w, base_h, t.bg);

    // Subtle browser title strip at top (quiet chrome, matching page theme).
    let chrome_h = 20;
    let chrome_bg = if t.bg.is_dark() {
        t.bg.blend(Rgba::rgb(255, 255, 255), 0.06)
    } else {
        t.bg.blend(Rgba::rgb(0, 0, 0), 0.05)
    };
    c.fill_rect(0, 0, w, chrome_h, chrome_bg);
    c.fill_rect(0, chrome_h - 1, w, 1, t.border);
    c.fill_rounded_rect(8, 6, 8, 8, 4, t.accent);
    c.draw_text(22, 7, &page.title, 1, w - 72, t.muted);
    let badge = if page.is_interactive_3d {
        "3D"
    } else if page.has_canvas {
        "CANVAS"
    } else {
        "HTML"
    };
    let bw = badge.len() as i32 * 6 + 6;
    c.draw_text(w - bw - 6, 7, badge, 1, bw, t.muted);

    let pad = 16;
    let content_w = w - pad * 2;
    let mut y = chrome_h + 10;

    // Special case: full-viewport 3D / WebGL / Canvas page with very little HTML text.
    let non_canvas_blocks = page
        .blocks
        .iter()
        .filter(|b| !matches!(b, Block::CanvasViewport { .. }))
        .count();
    if (page.is_interactive_3d || page.has_canvas) && non_canvas_blocks <= 2 {
        draw_3d_viewport(
            &mut c,
            pad,
            y,
            content_w,
            h - y - 14,
            t,
            &page.title,
            page.is_interactive_3d,
        );
        c.stroke_rect(0, 0, w, h, 1, t.border);
        return fit_rgba(&c.into_image(), size);
    }

    for block in &page.blocks {
        if y >= h - 14 {
            break;
        }
        match block {
            Block::Header {
                brand,
                links,
                bg,
                fg,
            } => {
                let hbg = bg.unwrap_or(t.surface);
                let hfg = fg.unwrap_or_else(|| {
                    if hbg.is_dark() {
                        Rgba::rgb(242, 245, 250)
                    } else {
                        Rgba::rgb(24, 27, 34)
                    }
                });
                let bar_y = if y == chrome_h + 10 { chrome_h } else { y };
                let bar_h = 26;
                c.fill_rect(0, bar_y, w, bar_h, hbg);
                c.fill_rect(0, bar_y + bar_h - 1, w, 1, t.border);
                let btext = if brand.is_empty() { &page.title } else { brand };
                c.draw_text(pad, bar_y + 9, btext, 1, content_w / 2, hfg);
                let mut lx = w - pad;
                for link in links.iter().rev().take(4) {
                    let lw = link.chars().count() as i32 * 6;
                    lx -= lw + 10;
                    if lx <= pad + content_w / 2 {
                        break;
                    }
                    c.draw_text(lx, bar_y + 9, link, 1, lw + 2, hfg.with_alpha(200));
                }
                y = bar_y + bar_h + 12;
            }
            Block::Heading { level, text, color } => {
                let scale = if *level == 1 { 2 } else { 1 };
                let col = color.unwrap_or(t.text);
                y = c.draw_text_wrapped(pad, y, text, scale, content_w, 2, col);
                if *level == 1 {
                    y += 3;
                    c.fill_rect(pad, y, (content_w / 4).max(32), 2, t.accent);
                    y += 8;
                } else {
                    y += 5;
                }
            }
            Block::Paragraph { text, color } => {
                let col = color.unwrap_or(t.muted);
                y = c.draw_text_wrapped(pad, y, text, 1, content_w, 3, col);
                y += 6;
            }
            Block::List(items) => {
                for item in items.iter().take(5) {
                    if y + 10 >= h - 10 {
                        break;
                    }
                    c.fill_circle((pad + 3) as f32, (y + 3) as f32, 2.0, t.accent);
                    y = c.draw_text_wrapped(pad + 10, y, item, 1, content_w - 10, 1, t.text);
                    y += 2;
                }
                y += 4;
            }
            Block::Table { headers, rows } => {
                let cols = headers
                    .len()
                    .max(rows.first().map(|r| r.len()).unwrap_or(0))
                    .clamp(1, 4);
                let col_w = content_w / cols as i32;
                let row_h = 15;
                let table_top = y;
                if !headers.is_empty() && y + row_h < h - 8 {
                    c.fill_rect(pad, y, content_w, row_h, t.surface);
                    for (ci, htxt) in headers.iter().take(cols).enumerate() {
                        c.draw_text(
                            pad + ci as i32 * col_w + 4,
                            y + 4,
                            htxt,
                            1,
                            col_w - 8,
                            t.text,
                        );
                    }
                    y += row_h;
                }
                for (ri, row) in rows.iter().take(4).enumerate() {
                    if y + row_h >= h - 8 {
                        break;
                    }
                    if ri % 2 == 1 {
                        c.fill_rect(pad, y, content_w, row_h, t.surface.with_alpha(120));
                    }
                    c.fill_rect(pad, y, content_w, 1, t.border);
                    for (ci, cell) in row.iter().take(cols).enumerate() {
                        c.draw_text(
                            pad + ci as i32 * col_w + 4,
                            y + 4,
                            cell,
                            1,
                            col_w - 8,
                            t.muted,
                        );
                    }
                    y += row_h;
                }
                c.stroke_rect(pad, table_top, content_w, y - table_top, 1, t.border);
                y += 8;
            }
            Block::Code(code) => {
                let box_h = 28.min(h - y - 10);
                if box_h >= 18 {
                    c.fill_rounded_rect(pad, y, content_w, box_h, 4, t.surface);
                    c.stroke_rect(pad, y, content_w, box_h, 1, t.border);
                    c.draw_text_wrapped(pad + 6, y + 6, code, 1, content_w - 12, 2, t.text);
                    y += box_h + 8;
                }
            }
            Block::Image(img) => {
                let avail_h = (h - y - 12).min(112);
                if avail_h >= 32 {
                    let (_, ph) = c.blit_fit(img, pad, y, content_w as u32, avail_h as u32);
                    if ph > 0 {
                        y += ph as i32 + 8;
                    }
                }
            }
            Block::CanvasViewport { is_3d, label } => {
                let vh = (h - y - 12).clamp(64, 150);
                let lbl = if label.is_empty() { &page.title } else { label };
                draw_3d_viewport(&mut c, pad, y, content_w, vh, t, lbl, *is_3d);
                y += vh + 8;
            }
        }
    }

    // If the HTML had almost no recognized content blocks, show the title + clean structure.
    if page.blocks.is_empty() {
        y = c.draw_text_wrapped(pad, y + 6, &page.title, 2, content_w, 2, t.text);
        y += 8;
        c.fill_rect(pad, y, (content_w / 3).max(40), 2, t.accent);
        y += 14;
        for pct in [92, 85, 96, 68] {
            if y + 8 >= h - 10 {
                break;
            }
            c.fill_rounded_rect(pad, y, (content_w * pct) / 100, 5, 2, t.border);
            y += 12;
        }
    }

    c.stroke_rect(0, 0, w, h, 1, t.border);
    fit_rgba(&c.into_image(), size)
}

#[allow(clippy::too_many_arguments)]
fn draw_3d_viewport(
    c: &mut Canvas,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    t: &PageTheme,
    label: &str,
    is_3d: bool,
) {
    let vp_bg = if t.bg.is_dark() {
        t.surface
    } else {
        Rgba::rgb(22, 26, 34)
    };
    let vp_border = vp_bg.blend(Rgba::rgb(255, 255, 255), 0.16);
    let grid_c = vp_bg.blend(Rgba::rgb(255, 255, 255), 0.10);
    let accent = t.accent;

    c.fill_rounded_rect(x, y, w, h, 6, vp_bg);
    c.stroke_rect(x, y, w, h, 1, vp_border);

    let cx = x as f32 + w as f32 * 0.5;
    let cy = y as f32 + h as f32 * 0.52;

    if is_3d {
        // Perspective ground grid lines (subtle, technical, no glow).
        let horizon = y as f32 + h as f32 * 0.58;
        let bottom = (y + h - 8) as f32;
        for step in 0..5 {
            let frac = step as f32 / 4.0;
            let gy = horizon + (bottom - horizon) * frac * frac;
            c.draw_line((x + 12) as f32, gy, (x + w - 12) as f32, gy, 1.0, grid_c);
        }
        for k in -3..=3 {
            let bx = cx + k as f32 * (w as f32 * 0.14);
            let tx = cx + k as f32 * (w as f32 * 0.045);
            c.draw_line(tx, horizon, bx, bottom, 1.0, grid_c);
        }

        // Crisp isometric 3D cube wireframe + shaded top face.
        let r = (w.min(h) as f32 * 0.24).clamp(18.0, 54.0);
        let top = (cx, cy - r);
        let left = (cx - r * 0.88, cy - r * 0.48);
        let right = (cx + r * 0.88, cy - r * 0.48);
        let mid = (cx, cy);
        let bleft = (cx - r * 0.88, cy + r * 0.52);
        let bright = (cx + r * 0.88, cy + r * 0.52);
        let bot = (cx, cy + r);

        c.fill_polygon(&[top, right, mid, left], accent.with_alpha(95));
        c.fill_polygon(&[left, mid, bot, bleft], accent.with_alpha(55));
        c.fill_polygon(&[mid, right, bright, bot], accent.with_alpha(35));

        let edge = accent.blend(Rgba::rgb(255, 255, 255), 0.35);
        for (a, b) in [
            (top, left),
            (top, right),
            (left, mid),
            (right, mid),
            (left, bleft),
            (right, bright),
            (mid, bot),
            (bleft, bot),
            (bright, bot),
        ] {
            c.draw_line(a.0, a.1, b.0, b.1, 1.4, edge);
        }

        // Tiny RGB axis triad in bottom-left corner.
        let ax = (x + 18) as f32;
        let ay = (y + h - 18) as f32;
        c.draw_line(ax, ay, ax + 14.0, ay, 1.4, Rgba::rgb(224, 92, 92));
        c.draw_line(ax, ay, ax, ay - 14.0, 1.4, Rgba::rgb(96, 196, 118));
        c.draw_line(ax, ay, ax - 8.0, ay + 6.0, 1.4, Rgba::rgb(92, 152, 232));
    } else {
        // 2D Canvas geometric preview.
        for gx in (x + 20..x + w - 12).step_by(24) {
            c.fill_rect(gx, y + 6, 1, h - 12, grid_c);
        }
        for gy in (y + 20..y + h - 12).step_by(24) {
            c.fill_rect(x + 6, gy, w - 12, 1, grid_c);
        }
        let rad = (w.min(h) as f32 * 0.22).clamp(14.0, 40.0);
        c.fill_circle(cx - rad * 0.4, cy, rad, accent.with_alpha(120));
        c.fill_rounded_rect(
            cx as i32,
            (cy - rad * 0.7) as i32,
            (rad * 1.4) as i32,
            (rad * 1.4) as i32,
            4,
            Rgba::rgb(220, 228, 240).with_alpha(80),
        );
    }

    // Quiet top-left label inside viewport.
    c.draw_text(x + 10, y + 10, label, 1, w - 80, Rgba::rgb(232, 236, 244));
    let kind = if is_3d { "WebGL 3D" } else { "Canvas" };
    c.draw_text(
        x + w - (kind.len() as i32 * 6) - 10,
        y + 10,
        kind,
        1,
        64,
        Rgba::rgb(156, 168, 186),
    );
}

// ---------------------------------------------------------------------------
// CSS style extraction (colors & theme hints)
// ---------------------------------------------------------------------------

fn apply_css_rules(css: &str, theme: &mut PageTheme) {
    // Strip CSS /* comments */ boundedly.
    let mut cleaned = String::with_capacity(css.len().min(64 * 1024));
    let bytes = css.as_bytes();
    let mut i = 0;
    while i < bytes.len() && cleaned.len() < 64 * 1024 {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            cleaned.push(bytes[i] as char);
            i += 1;
        }
    }

    let mut pos = 0;
    let mut rules = 0;
    while pos < cleaned.len() && rules < 256 {
        let Some(open) = cleaned[pos..].find('{') else {
            break;
        };
        let sel = cleaned[pos..pos + open].trim().to_ascii_lowercase();
        let body_start = pos + open + 1;
        let Some(close) = cleaned[body_start..].find('}') else {
            break;
        };
        let body = &cleaned[body_start..body_start + close];
        pos = body_start + close + 1;
        rules += 1;

        if sel.starts_with("@media") {
            if sel.contains("prefers-color-scheme: dark") && !theme.bg.is_dark() {
                // Only apply dark media query if no explicit light bg was already set.
                *theme = PageTheme::dark();
            }
            continue;
        }

        let is_root = sel
            .split(',')
            .any(|s| matches!(s.trim(), "html" | "body" | ":root" | "html, body"));
        let is_header = sel
            .split(',')
            .any(|s| matches!(s.trim(), "header" | "nav" | ".header" | ".navbar"));
        let is_accent_sel = sel
            .split(',')
            .any(|s| matches!(s.trim(), "a" | "button" | ".btn" | ".primary"));

        for decl in body.split(';') {
            let Some((k, v)) = decl.split_once(':') else {
                continue;
            };
            let prop = k.trim().to_ascii_lowercase();
            let val = v
                .trim()
                .strip_suffix("!important")
                .map(str::trim)
                .unwrap_or(v.trim());
            if is_root {
                if matches!(prop.as_str(), "background" | "background-color" | "--bg" | "--background" | "--bg-color")
                    && let Some(c) = first_color_in_value(val)
                {
                    theme.adapt_to_bg(c);
                } else if matches!(prop.as_str(), "color" | "--text" | "--fg" | "--text-color")
                    && let Some(c) = parse_css_color(val)
                {
                    theme.text = c;
                    theme.muted = c.blend(theme.bg, 0.42);
                } else if matches!(prop.as_str(), "--accent" | "--primary" | "--brand")
                    && let Some(c) = parse_css_color(val)
                {
                    theme.accent = c;
                }
            } else if is_header {
                if matches!(prop.as_str(), "background" | "background-color")
                    && let Some(c) = first_color_in_value(val)
                {
                    theme.header_bg = Some(c);
                } else if prop == "color"
                    && let Some(c) = parse_css_color(val)
                {
                    theme.header_fg = Some(c);
                }
            } else if is_accent_sel
                && matches!(prop.as_str(), "background" | "background-color" | "color")
                && let Some(c) = first_color_in_value(val)
                && (c.0 as i32 - c.1 as i32).abs()
                    + (c.1 as i32 - c.2 as i32).abs()
                    + (c.0 as i32 - c.2 as i32).abs()
                    > 60
            {
                theme.accent = c;
            }
        }
    }
}

fn first_color_in_value(val: &str) -> Option<Rgba> {
    if let Some(c) = parse_css_color(val) {
        return Some(c);
    }
    // Extract first `#hex` or `rgb(...)` token inside shorthand `background: ...` or gradients.
    for tok in val.split(|c: char| c.is_whitespace() || c == ',') {
        let tok = tok.trim_matches(|c| c == '(' || c == ')');
        if let Some(c) = parse_css_color(tok) {
            return Some(c);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Safe image loading (data:image/* and strictly confined same-directory images)
// ---------------------------------------------------------------------------

fn load_safe_html_image(
    src: &str,
    base_dir: Option<&Path>,
    limits: &DecodeLimits,
) -> Option<RgbaImage> {
    let src = src.trim();
    if src.is_empty() {
        return None;
    }
    let lower = src.to_ascii_lowercase();

    // 1. Inline data URI.
    if lower.starts_with("data:image/") {
        let (meta, payload) = src.split_once(',')?;
        let meta_lower = meta.to_ascii_lowercase();
        if meta_lower.contains("svg+xml") {
            let bytes = if meta_lower.contains(";base64") {
                decode_base64_capped(payload, MAX_DATA_URI_BYTES)?
            } else {
                percent_decode_capped(payload, MAX_DATA_URI_BYTES)
            };
            return render_svg_bytes(&bytes, 256).ok();
        }
        if meta_lower.contains(";base64") {
            let bytes = decode_base64_capped(payload, MAX_DATA_URI_BYTES)?;
            return decode_raster_bytes(&bytes, 256, limits);
        }
        return None;
    }

    // 2. Reject any remote URL, scheme, protocol-relative, or absolute path.
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file:")
        || lower.starts_with("//")
        || src.starts_with('/')
        || src.starts_with('\\')
        || src.contains(':')
    {
        return None;
    }

    let rel_str = src.split('?').next()?.split('#').next()?;
    let rel_path = Path::new(rel_str);
    // Reject any `..`, root dir, or prefix components before touching the filesystem.
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => return None,
        }
    }

    let dir = base_dir?;
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    let candidate = dir.join(rel_path);
    let canon_file = std::fs::canonicalize(&candidate).ok()?;
    if !canon_file.starts_with(&canon_dir) || !canon_file.is_file() {
        return None;
    }
    if !forge_core::cloud::background_read_allowed(&canon_file) {
        return None;
    }

    let f = File::open(&canon_file).ok()?;
    let mut bytes = Vec::new();
    f.take(MAX_LOCAL_IMG_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_LOCAL_IMG_BYTES {
        return None;
    }
    if canon_file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    {
        return render_svg_bytes(&bytes, 256).ok();
    }
    decode_raster_bytes(&bytes, 256, limits)
}

fn decode_raster_bytes(bytes: &[u8], max_edge: u32, limits: &DecodeLimits) -> Option<RgbaImage> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return decode_jpeg_scaled(bytes, Some(max_edge), limits)
            .ok()
            .map(|(img, _, _)| img);
    }
    let mut r = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut lim = Limits::default();
    lim.max_image_width = Some(32_768);
    lim.max_image_height = Some(32_768);
    lim.max_alloc = Some(limits.max_alloc_bytes);
    r.limits(lim);
    let dec = r.into_decoder().ok()?;
    let (w, h) = image::ImageDecoder::dimensions(&dec);
    if w == 0 || h == 0 || (w as u64 * h as u64) > limits.max_input_pixels {
        return None;
    }
    let img = DynamicImage::from_decoder(dec).ok()?;
    Some(fit(img, max_edge))
}

fn decode_base64_capped(input: &str, cap: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3 / 4).min(cap));
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            if out.len() >= cap {
                return None;
            }
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn percent_decode_capped(input: &str, cap: usize) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(cap));
    let mut i = 0;
    while i < bytes.len() && out.len() < cap {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(s) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(s, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal HTML tokenizer helpers
// ---------------------------------------------------------------------------

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
    }
    None
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let k_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = &attrs[k_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val = if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let v = &attrs[v_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                v
            } else {
                let v_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &attrs[v_start..i]
            };
            if key.eq_ignore_ascii_case(name) {
                return Some(decode_entities(val));
            }
        } else if key.is_empty() {
            i += 1;
        }
    }
    None
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&p| p <= 10) {
            let ent = &after[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" | "#39" => out.push('\''),
                "nbsp" => out.push(' '),
                "ndash" => out.push('-'),
                "mdash" => out.push('-'),
                "copy" => out.push_str("(c)"),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Ok(cp) = u32::from_str_radix(&ent[2..], 16)
                        && let Some(ch) = char::from_u32(cp)
                    {
                        out.push(ch);
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Ok(cp) = ent[1..].parse::<u32>()
                        && let Some(ch) = char::from_u32(cp)
                    {
                        out.push(ch);
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_over_256k_with_multibyte_utf8_at_boundary_does_not_panic() {
        let prefix = "<!doctype html><html><head><title>UTF8</title></head><body><p>";
        let pad_len = (256 * 1024) - prefix.len() - 1;
        let mut html = String::with_capacity(256 * 1024 + 64);
        html.push_str(prefix);
        html.extend(std::iter::repeat_n('a', pad_len));
        // 4-byte UTF-8 character straddling byte offset 262_144 (bytes 262_143..262_147).
        html.push('\u{1F980}');
        html.push_str("</p></body></html>");
        assert!(!html.is_char_boundary(256 * 1024));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utf8-boundary.html");
        std::fs::write(&path, html.as_bytes()).unwrap();

        let img = render_html_thumbnail(&path, 256, &DecodeLimits::default(), None).unwrap();
        assert_eq!((img.width(), img.height()), (256, 192));
    }
}
