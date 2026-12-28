//! Visual design: quiet studio graphite/alabaster surfaces subtly tinted towards the user's
//! accent colour (chosen in Settings › Appearance), disciplined 4px spacing grid, crisp
//! hairlines, and native vector line icons.
//!
//! Surfaces, darkest to lightest in the dark theme: `sunken` (inputs & code), `chrome` (tab
//! strip, toolbar, sidebar, status bar), `content` (file list, columns, preview) and `raised`
//! (windows, menus, floating overlays). Code that paints with the accent calls [`accent`].

use egui::{
    Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Sense, Shadow, Stroke, TextStyle, Ui,
    Visuals, pos2, vec2,
};

#[allow(unused_imports)]
pub use crate::icons::{
    Icon, button as icon_button, paint as paint_icon, segmented as segmented_icons,
};

use crate::settings::Accent;

/// The default accent (Blue). Prefer [`accent`], which follows the user's choice and keeps
/// its contrast on the light theme.
pub const ACCENT: Color32 = Color32::from_rgb(72, 118, 176);

/// Accent presets offered in Settings › Appearance, in swatch order.
pub const ACCENTS: [(Accent, &str); 7] = [
    (Accent::Blue, "Blue"),
    (Accent::Purple, "Purple"),
    (Accent::Pink, "Pink"),
    (Accent::Red, "Red"),
    (Accent::Orange, "Orange"),
    (Accent::Green, "Green"),
    (Accent::Teal, "Teal"),
];

/// The preset's own colour: swatches, the icon tile, and the base every theme colour is
/// derived from.
pub fn accent_base(accent: Accent) -> Color32 {
    match accent {
        Accent::Blue => ACCENT,
        Accent::Purple => Color32::from_rgb(151, 117, 250),
        Accent::Pink => Color32::from_rgb(232, 98, 170),
        Accent::Red => Color32::from_rgb(232, 72, 85),
        Accent::Orange => Color32::from_rgb(240, 135, 50),
        Accent::Green => Color32::from_rgb(52, 180, 110),
        Accent::Teal => Color32::from_rgb(32, 178, 190),
    }
}

/// Color-label swatches (Red, Yellow, Green, Blue, Purple) — used for culling labels.
pub const LABEL_COLORS: [Color32; 5] = [
    Color32::from_rgb(224, 82, 82),
    Color32::from_rgb(230, 190, 60),
    Color32::from_rgb(90, 180, 100),
    Color32::from_rgb(80, 140, 230),
    Color32::from_rgb(160, 100, 210),
];

/// Every colour of one theme and accent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub dark: bool,
    /// Accent for indicators, progress, links and accent text; legible on every surface.
    pub accent: Color32,
    /// Recessed surfaces: text fields, code blocks, segmented control tracks.
    pub sunken: Color32,
    /// The window shell: tab strip, toolbar, sidebar, status bar and card gutters.
    pub chrome: Color32,
    /// Sidebar background; the sidebar sits directly on the chrome.
    pub sidebar: Color32,
    /// The primary cards that hold the file listing, Miller columns and preview.
    pub content: Color32,
    /// Floating surfaces: command palette, Quick Look, modals, menus and popups.
    pub raised: Color32,
    /// Alternate list rows.
    pub stripe: Color32,
    /// Column header strip in details and columns views.
    pub header: Color32,
    /// Hovered rows, tiles and icon controls.
    pub hover: Color32,
    /// Hairline around cards, columns and the active tab.
    pub card_border: Color32,
    /// Fill of the filter and address fields on the toolbar.
    pub field: Color32,
    /// Primary body text; readable on every surface.
    pub text: Color32,
    /// Secondary / muted metadata text (WCAG AA on content and chrome).
    pub text_muted: Color32,
    pub border: Color32,
    /// Fill behind selected rows.
    pub selection: Color32,
    /// Text on `selection` (WCAG AA).
    pub selection_text: Color32,
    /// Quiet accent-tinted fill: selected tiles, active segmented control pill.
    pub accent_soft: Color32,
    /// Accent-coloured text on `accent_soft` (WCAG AA).
    pub accent_soft_text: Color32,
    /// Keyboard focus ring around the cursor row or tile.
    pub focus: Color32,
    /// Background of the selected sidebar entry (with an accent bar beside it).
    pub nav_selected: Color32,
    /// Fill behind inline shortcut keycaps.
    pub keycap_bg: Color32,
    /// Hairline border around inline shortcut keycaps.
    pub keycap_border: Color32,
}

impl Palette {
    pub fn new(dark: bool, accent: Accent) -> Self {
        let base = accent_base(accent);
        // Subtle OKLab tint keeps neutral studio chrome calm while honouring the accent.
        let tint = |lightness, chroma| surface(lightness, chroma, base);
        if dark {
            let chroma = 0.010;
            let content = tint(0.285, chroma);
            let raised = tint(0.312, chroma);
            let chrome = tint(0.205, chroma);
            let selection = darken_until(mix(content, base, 0.56), Color32::WHITE, 4.5);
            let text = tint(0.86, 0.005);
            let text_muted = readable(tint(0.65, 0.006), raised, 4.5);
            // Selected tiles show body text on this tint, so it never gets too bright.
            let accent_soft = darken_until(mix(content, base, 0.25), text, 4.5);
            Self {
                dark,
                accent: readable(base, raised, 4.5),
                sunken: tint(0.175, chroma),
                chrome,
                sidebar: chrome,
                content,
                raised,
                stripe: tint(0.294, chroma),
                header: tint(0.258, chroma),
                hover: tint(0.328, chroma),
                card_border: tint(0.348, chroma),
                field: tint(0.246, chroma),
                text,
                text_muted,
                border: tint(0.358, chroma),
                selection,
                selection_text: Color32::WHITE,
                accent_soft,
                accent_soft_text: readable(mix(base, Color32::WHITE, 0.35), accent_soft, 4.5),
                focus: Color32::WHITE,
                nav_selected: tint(0.278, 0.022),
                keycap_bg: tint(0.232, chroma),
                keycap_border: tint(0.365, chroma),
            }
        } else {
            let chroma = 0.009;
            let chrome = tint(0.942, chroma);
            let content = tint(0.996, 0.002);
            let selection = mix(content, base, 0.18);
            let selection_text = readable(mix(base, Color32::BLACK, 0.72), selection, 4.5);
            let accent_soft = mix(content, base, 0.12);
            let nav_selected = tint(0.898, 0.022);
            let text = tint(0.28, 0.008);
            let text_muted = readable(tint(0.54, 0.008), chrome, 4.5);
            Self {
                dark,
                accent: readable(base, chrome, 4.5),
                sunken: tint(0.966, 0.005),
                chrome,
                sidebar: chrome,
                content,
                raised: Color32::WHITE,
                stripe: tint(0.980, 0.004),
                header: tint(0.966, 0.006),
                hover: tint(0.950, 0.011),
                card_border: tint(0.888, chroma),
                field: Color32::WHITE,
                text,
                text_muted,
                border: tint(0.875, chroma),
                selection,
                selection_text,
                accent_soft,
                accent_soft_text: readable(mix(base, Color32::BLACK, 0.45), accent_soft, 4.5),
                focus: readable(readable(base, selection, 3.0), nav_selected, 3.0),
                nav_selected,
                keycap_bg: tint(0.952, 0.006),
                keycap_border: tint(0.855, chroma),
            }
        }
    }
}

/// The palette last applied with [`apply`].
pub fn palette(ctx: &egui::Context) -> Palette {
    ctx.data(|d| d.get_temp::<Palette>(palette_id()))
        .unwrap_or_else(|| Palette::new(ctx.global_style().visuals.dark_mode, Accent::default()))
}

/// The user's accent colour, adjusted for the current theme. Use it for anything that
/// should follow Settings › Appearance › Accent colour.
pub fn accent(ctx: &egui::Context) -> Color32 {
    palette(ctx).accent
}

/// Keyboard focus ring drawn around the cursor row or tile.
pub fn focus_ring(ctx: &egui::Context) -> Color32 {
    palette(ctx).focus
}

/// Gap between the window edge, the sidebar and the content cards (4px grid).
const GUTTER: i8 = 8;

/// Frame for the tab strip, toolbar and status bar: plain chrome.
pub fn chrome_frame(ctx: &egui::Context, margin: Margin) -> Frame {
    Frame::new().fill(palette(ctx).chrome).inner_margin(margin)
}

/// Frame for the left sidebar panel; the sidebar sits on the chrome.
pub fn sidebar_frame(ctx: &egui::Context) -> Frame {
    Frame::new()
        .fill(palette(ctx).sidebar)
        .inner_margin(Margin {
            left: GUTTER,
            right: 4,
            top: 4,
            bottom: 4,
        })
}

/// Frame for the central panel: chrome around the card(s) drawn with [`card`].
pub fn content_frame(ctx: &egui::Context) -> Frame {
    chrome_frame(
        ctx,
        Margin {
            left: GUTTER,
            right: GUTTER,
            top: 4,
            bottom: GUTTER,
        },
    )
}

/// Frame for side panels that hold a card (the preview).
pub fn content_side_frame(ctx: &egui::Context) -> Frame {
    chrome_frame(
        ctx,
        Margin {
            left: 0,
            right: GUTTER,
            top: 4,
            bottom: GUTTER,
        },
    )
}

/// The raised, rounded card that holds a file listing or the preview. `highlight` gives it
/// a crisp accent hairline border (the focused pane in dual-pane mode), with no glow.
pub fn card_frame(ctx: &egui::Context, highlight: bool) -> Frame {
    let p = palette(ctx);
    let stroke = if highlight {
        Stroke::new(1.5, p.accent.gamma_multiply(0.8))
    } else {
        Stroke::new(1.0, p.card_border)
    };
    let shadow = if p.dark {
        Shadow::NONE
    } else {
        Shadow {
            offset: [0, 1],
            blur: 4,
            spread: 0,
            color: Color32::from_black_alpha(12),
        }
    };
    Frame::new()
        .fill(p.content)
        .stroke(stroke)
        .shadow(shadow)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(6))
}

/// Shows `add_contents` in a [`card_frame`] that fills the available space.
pub fn card<R>(
    ui: &mut egui::Ui,
    highlight: bool,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    card_frame(ui.ctx(), highlight)
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            add_contents(ui)
        })
        .inner
}

/// Lays out `add_contents` in exactly the available width. Anything wider is clipped
/// instead of widening `ui`: in a side panel that would grow the panel past its size and
/// slide it under the listing.
pub fn clip_to_width<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let rect = ui.available_rect_before_wrap();
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(*ui.layout()));
    child.shrink_clip_rect(rect);
    let r = add_contents(&mut child);
    let bottom = child.min_rect().bottom().min(rect.bottom());
    ui.advance_cursor_after_rect(egui::Rect::from_min_max(
        rect.min,
        egui::pos2(rect.right(), bottom),
    ));
    r
}

/// A toolbar toggle: a ghost button that becomes an accent-tinted control when `selected`.
#[allow(dead_code)]
pub fn pill_toggle(ui: &mut egui::Ui, selected: bool, icon: &str) -> egui::Response {
    let p = palette(ui.ctx());
    let button = if selected {
        egui::Button::new(egui::RichText::new(icon).color(p.accent_soft_text))
            .fill(p.accent_soft)
            .stroke(Stroke::new(1.0, p.accent.gamma_multiply(0.45)))
    } else {
        egui::Button::new(icon).frame_when_inactive(false)
    };
    ui.add(
        button
            .selected(selected)
            .corner_radius(CornerRadius::same(8))
            .min_size(egui::vec2(28.0, 28.0)),
    )
}

/// Styles text fields in `ui` as crisp toolbar inputs: hairline at rest and accent outline
/// while focused (8px radius, 4px grid).
pub fn pill_field_style(ui: &mut egui::Ui) {
    let p = palette(ui.ctx());
    let v = ui.visuals_mut();
    for state in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
    ] {
        state.corner_radius = CornerRadius::same(8);
    }
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.card_border);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.border);
    v.selection.stroke = Stroke::new(1.5, p.accent);
}

/// A toolbar icon button with no fill until hovered.
pub fn ghost_button(icon: &str) -> egui::Button<'_> {
    egui::Button::new(icon)
        .frame_when_inactive(false)
        .corner_radius(CornerRadius::same(8))
        .min_size(egui::vec2(28.0, 28.0))
}

/// Retained for API compatibility; intentionally a no-op so chrome stays free of glows.
#[allow(dead_code)]
pub fn paint_glow(_painter: &egui::Painter, _rect: egui::Rect, _color: Color32) {}

/// Paints `rect` with a left-to-right tone shift from `from` to `to`.
pub fn paint_hgradient(painter: &egui::Painter, rect: egui::Rect, from: Color32, to: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), from);
    mesh.colored_vertex(rect.right_top(), to);
    mesh.colored_vertex(rect.left_bottom(), from);
    mesh.colored_vertex(rect.right_bottom(), to);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 2, 3);
    painter.add(mesh);
}

/// The far end of a subtle single-hue tone shift (drive usage bar): keeps the same hue
/// with a small lightness step instead of shifting across hues.
pub fn accent_gradient_end(ctx: &egui::Context) -> Color32 {
    let [l, a, b] = to_oklab(accent(ctx));
    from_oklab([(l + 0.03).min(0.95), a, b])
}

/// Icons of plain files and documents: a calm neutral tinted lightly toward the accent.
pub fn neutral_icon(ctx: &egui::Context) -> Color32 {
    let p = palette(ctx);
    mix(p.text_muted, p.accent, 0.12)
}

/// Primary filled action button (used in modals and empty/confirmation states).
pub fn primary_button<'a>(ctx: &egui::Context, label: &'a str) -> egui::Button<'a> {
    let p = palette(ctx);
    let (fill, fg) = if p.dark {
        (p.selection, p.selection_text)
    } else {
        (p.accent, Color32::WHITE)
    };
    egui::Button::new(egui::RichText::new(label).color(fg))
        .fill(fill)
        .stroke(Stroke::new(1.0, fill))
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(72.0, 28.0))
}

/// Quiet secondary action button.
pub fn secondary_button<'a>(ctx: &egui::Context, label: &'a str) -> egui::Button<'a> {
    let p = palette(ctx);
    egui::Button::new(egui::RichText::new(label).color(p.text))
        .fill(p.raised)
        .stroke(Stroke::new(1.0, p.card_border))
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(72.0, 28.0))
}

/// Destructive primary action button.
pub fn danger_button<'a>(label: &'a str) -> egui::Button<'a> {
    let fill = Color32::from_rgb(196, 56, 62);
    egui::Button::new(egui::RichText::new(label).color(Color32::WHITE))
        .fill(fill)
        .stroke(Stroke::new(1.0, fill))
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(72.0, 28.0))
}

/// Renders an inline keyboard shortcut keycap (signature detail for palette & Quick Look).
pub fn keycap(ui: &mut Ui, text: &str) {
    if text.is_empty() {
        return;
    }
    let p = palette(ui.ctx());
    let font = FontId::monospace(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, p.text_muted);
    let pad = vec2(6.0, 2.0);
    let size = vec2((galley.size().x + pad.x * 2.0).max(20.0), 20.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(4), p.keycap_bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, p.keycap_border),
        egui::StrokeKind::Inside,
    );
    let pos = pos2(
        rect.center().x - galley.size().x / 2.0,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(pos, galley, p.text_muted);
}

/// Renders a multi-key shortcut like `Ctrl+Shift+3` as separate compact keycaps,
/// preserving canonical left-to-right modifier order even inside a right-to-left layout.
pub fn keycap_chord(ui: &mut Ui, chord: &str) {
    if chord.is_empty() {
        return;
    }
    let mut parts: Vec<&str> = Vec::new();
    // Preserve trailing `+` key (e.g. `Ctrl++`).
    if let Some(prefix) = chord.strip_suffix("++") {
        parts.extend(prefix.split('+').filter(|s| !s.is_empty()));
        parts.push("+");
    } else if chord == "+" {
        parts.push("+");
    } else {
        parts.extend(chord.split('+').filter(|s| !s.is_empty()));
    }
    if ui.layout().main_dir() == egui::Direction::RightToLeft {
        parts.reverse();
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for part in parts {
            keycap(ui, part);
        }
    });
}

fn palette_id() -> egui::Id {
    egui::Id::new("zxraw-theme-palette")
}

pub fn apply(ctx: &egui::Context, dark: bool, accent: Accent, scale: f32) {
    let p = Palette::new(dark, accent);
    ctx.data_mut(|d| d.insert_temp(palette_id(), p));
    let mut v = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    let chroma = if dark { 0.010 } else { 0.009 };
    let tint = |lightness| surface(lightness, chroma, accent_base(accent));
    v.panel_fill = p.chrome;
    v.window_fill = p.raised;
    v.extreme_bg_color = p.sunken;
    v.faint_bg_color = p.stripe;
    v.code_bg_color = p.sunken;
    v.window_stroke = Stroke::new(1.0, if dark { tint(0.38) } else { tint(0.86) });
    v.hyperlink_color = p.accent;
    v.widgets.noninteractive.fg_stroke.color = p.text;
    v.weak_text_color = Some(p.text_muted);
    v.text_cursor.stroke = Stroke::new(2.0, p.accent);
    // Keep selected list rows opaque, with text colors that retain WCAG AA contrast.
    v.selection.bg_fill = p.selection;
    v.selection.stroke = Stroke::new(1.0, p.selection_text);

    // Widgets: quiet neutral steps at rest, hover and press; crisp hairlines, no glow.
    let (rest, hover, press, rest_edge, hover_edge, rail) = if dark {
        (
            tint(0.34),
            tint(0.38),
            tint(0.315),
            tint(0.39),
            tint(0.45),
            tint(0.35),
        )
    } else {
        (
            Color32::WHITE,
            tint(0.952),
            tint(0.925),
            tint(0.865),
            tint(0.805),
            tint(0.90),
        )
    };
    let w = &mut v.widgets;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.bg_fill = p.raised;
    w.noninteractive.weak_bg_fill = p.raised;
    w.inactive.weak_bg_fill = rest;
    w.inactive.bg_fill = rail;
    w.inactive.bg_stroke = Stroke::new(1.0, rest_edge);
    w.hovered.weak_bg_fill = hover;
    w.hovered.bg_fill = hover;
    w.hovered.bg_stroke = Stroke::new(1.0, hover_edge);
    w.active.weak_bg_fill = press;
    w.active.bg_fill = press;
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.open.weak_bg_fill = hover;
    w.open.bg_fill = hover;
    w.open.bg_stroke = Stroke::new(1.0, hover_edge);
    let r = CornerRadius::same(6);
    for state in [
        &mut w.noninteractive,
        &mut w.inactive,
        &mut w.hovered,
        &mut w.active,
        &mut w.open,
    ] {
        state.corner_radius = r;
        state.expansion = 0.0;
    }

    // Soft neutral elevation shadows for floating overlays/menus only.
    let shade = if dark { 110 } else { 36 };
    v.window_shadow = Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(shade),
    };
    v.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(shade / 4 * 3),
    };
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(8);
    v.slider_trailing_fill = true;
    ctx.set_visuals(v);

    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 4.0);
        s.spacing.button_padding = egui::vec2(8.0, 3.0);
        s.spacing.interact_size.y = 22.0;
        s.text_styles = [
            (
                TextStyle::Small,
                FontId::new(11.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(13.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Heading,
                FontId::new(16.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(12.0, FontFamily::Monospace),
            ),
        ]
        .into();
    });
    ctx.set_zoom_factor(scale.clamp(0.5, 3.0));
}

pub fn muted(ui: &egui::Ui) -> Color32 {
    palette(ui.ctx()).text_muted
}

/// Paints the accent bar marking the selected sidebar entry or tab: a crisp rounded bar
/// along the left edge (`vertical`) or bottom edge of `rect`, with no glow.
pub fn paint_indicator(ui: &egui::Ui, rect: egui::Rect, vertical: bool) {
    let accent = accent(ui.ctx());
    let bar = if vertical {
        let h = (rect.height() * 0.55).clamp(12.0, 18.0);
        egui::Rect::from_center_size(
            egui::pos2(rect.left() + 1.5, rect.center().y),
            egui::vec2(3.0, h),
        )
    } else {
        let w = (rect.width() * 0.36).clamp(12.0, 24.0);
        egui::Rect::from_center_size(
            egui::pos2(rect.center().x, rect.bottom() - 1.5),
            egui::vec2(w, 2.5),
        )
    };
    ui.painter().rect_filled(bar, CornerRadius::same(2), accent);
}

/// A neutral surface: OKLab `lightness` with `chroma` in the hue of `accent`.
fn surface(lightness: f32, chroma: f32, accent: Color32) -> Color32 {
    let [_, a, b] = to_oklab(accent);
    let len = a.hypot(b).max(1e-6);
    from_oklab([lightness, a / len * chroma, b / len * chroma])
}

fn to_linear(c: u8) -> f32 {
    let s = f32::from(c) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn from_linear(l: f32) -> u8 {
    let s = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// sRGB to OKLab (Björn Ottosson's matrices).
fn to_oklab(c: Color32) -> [f32; 3] {
    let (r, g, b) = (to_linear(c.r()), to_linear(c.g()), to_linear(c.b()));
    let l = (0.412_221_47 * r + 0.536_332_55 * g + 0.051_445_99 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

fn from_oklab([l, a, b]: [f32; 3]) -> Color32 {
    let l_ = (l + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m_ = (l - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
    let s_ = (l - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    Color32::from_rgb(
        from_linear(4.076_741_7 * l_ - 3.307_711_6 * m_ + 0.230_969_94 * s_),
        from_linear(-1.268_438 * l_ + 2.609_757_4 * m_ - 0.341_319_38 * s_),
        from_linear(-0.004_196_086_3 * l_ - 0.703_418_6 * m_ + 1.707_614_7 * s_),
    )
}

/// `a` blended towards `b` by `t` (0 ..= 1), in gamma space.
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let channel = |x: u8, y: u8| {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

/// `color`, lightened or darkened (away from `background`) just enough to reach `ratio`.
fn readable(color: Color32, background: Color32, ratio: f64) -> Color32 {
    let towards = if luminance(background) < 0.18 {
        Color32::WHITE
    } else {
        Color32::BLACK
    };
    (0..=20)
        .map(|step| mix(color, towards, step as f32 / 20.0))
        .find(|&c| contrast_ratio(c, background) >= ratio)
        .unwrap_or(towards)
}

/// `fill`, darkened just enough that `text` on it reaches `ratio`.
fn darken_until(fill: Color32, text: Color32, ratio: f64) -> Color32 {
    (0..=20)
        .map(|step| mix(fill, Color32::BLACK, step as f32 / 20.0))
        .find(|&c| contrast_ratio(text, c) >= ratio)
        .unwrap_or(Color32::BLACK)
}

/// WCAG 2.x relative luminance of an opaque color.
fn luminance(c: Color32) -> f64 {
    let linear = |channel: u8| {
        let s = f64::from(channel) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
}

/// WCAG 2.x contrast ratio between two opaque colors (1.0 ..= 21.0).
fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palettes() -> impl Iterator<Item = (Accent, Palette)> {
        ACCENTS.into_iter().flat_map(|(accent, _)| {
            [true, false]
                .into_iter()
                .map(move |dark| (accent, Palette::new(dark, accent)))
        })
    }

    #[test]
    fn selected_row_text_meets_wcag_aa() {
        for (accent, p) in palettes() {
            let ratio = contrast_ratio(p.selection_text, p.selection);
            assert!(
                ratio >= 4.5,
                "selection text ratio {ratio:.2} ({accent:?}, dark={})",
                p.dark
            );
        }
    }

    #[test]
    fn selected_tab_and_sidebar_text_meets_wcag_aa() {
        // Selected buttons draw `selection_text` on their own fill (tab, sidebar entry).
        for (accent, p) in palettes() {
            for fill in [p.content, p.nav_selected] {
                let ratio = contrast_ratio(p.selection_text, fill);
                assert!(
                    ratio >= 4.5,
                    "selected text ratio {ratio:.2} on {fill:?} ({accent:?}, dark={})",
                    p.dark
                );
            }
        }
    }

    #[test]
    fn accent_text_meets_wcag_aa_on_every_surface() {
        for (accent, p) in palettes() {
            for surface in [p.sunken, p.chrome, p.sidebar, p.content, p.raised] {
                let ratio = contrast_ratio(p.accent, surface);
                assert!(
                    ratio >= 4.5,
                    "accent ratio {ratio:.2} on {surface:?} ({accent:?}, dark={})",
                    p.dark
                );
            }
        }
    }

    #[test]
    fn muted_text_meets_wcag_aa_on_primary_surfaces() {
        for (accent, p) in palettes() {
            for surface in [p.chrome, p.content, p.raised] {
                let ratio = contrast_ratio(p.text_muted, surface);
                assert!(
                    ratio >= 4.5,
                    "muted text ratio {ratio:.2} on {surface:?} ({accent:?}, dark={})",
                    p.dark
                );
            }
        }
    }

    #[test]
    fn focus_ring_meets_non_text_contrast_on_selection_and_panel() {
        for (accent, p) in palettes() {
            for background in [p.selection, p.content, p.nav_selected] {
                let ratio = contrast_ratio(p.focus, background);
                assert!(
                    ratio >= 3.0,
                    "focus ring ratio {ratio:.2} on {background:?} ({accent:?}, dark={})",
                    p.dark
                );
            }
        }
    }

    #[test]
    fn surfaces_are_layered_and_body_text_stays_readable() {
        // CIE L* (0 ..= 100) of a colour.
        let lightness = |c: Color32| {
            let y = luminance(c);
            if y > 0.008_856 {
                116.0 * y.cbrt() - 16.0
            } else {
                903.3 * y
            }
        };
        for (accent, p) in palettes() {
            // The content card must stand clearly off the chrome around it.
            let step = lightness(p.content) - lightness(p.chrome);
            let wanted = if p.dark { 8.0..=14.0 } else { 3.0..=10.0 };
            assert!(
                wanted.contains(&step),
                "card vs chrome L* step {step:.1} ({accent:?}, dark={})",
                p.dark
            );
            for surface in [
                p.chrome,
                p.sidebar,
                p.content,
                p.raised,
                p.nav_selected,
                p.stripe,
                p.header,
                p.hover,
                p.field,
            ] {
                let ratio = contrast_ratio(p.text, surface);
                assert!(
                    ratio >= 4.5,
                    "text ratio {ratio:.2} on {surface:?} ({accent:?})"
                );
            }
        }
    }

    #[test]
    fn accent_pill_and_selected_tile_text_meet_wcag_aa() {
        for (accent, p) in palettes() {
            for (text, what) in [(p.accent_soft_text, "pill icon"), (p.text, "tile label")] {
                let ratio = contrast_ratio(text, p.accent_soft);
                assert!(
                    ratio >= 4.5,
                    "{what} ratio {ratio:.2} on {:?} ({accent:?}, dark={})",
                    p.accent_soft,
                    p.dark
                );
            }
        }
    }

    #[test]
    fn neutrals_carry_a_visible_tint_of_the_accent() {
        for (accent, p) in palettes() {
            let [_, a, b] = to_oklab(p.chrome);
            let chroma = a.hypot(b);
            assert!(
                (0.008..=0.03).contains(&chroma),
                "chrome chroma {chroma:.3} ({accent:?}, dark={})",
                p.dark
            );
        }
    }

    #[test]
    fn oklab_round_trips() {
        for c in [
            ACCENT,
            Color32::from_gray(37),
            Color32::from_rgb(232, 72, 85),
        ] {
            assert_eq!(from_oklab(to_oklab(c)), c);
        }
    }

    #[test]
    fn old_settings_files_keep_the_blue_accent() {
        let old: crate::settings::Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(*old.accent, Accent::Blue);
        assert_eq!(accent_base(*old.accent), ACCENT);
        let accents: Vec<Accent> = ACCENTS.iter().map(|(a, _)| *a).collect();
        assert_eq!(accents[0], Accent::default());
    }
}
