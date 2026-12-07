use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use fontdue::{Font, FontSettings, Metrics};
use kainote_protocol::Rect;

use crate::Canvas;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontStyle {
    Sans,
    SansBold,
    Serif,
    SerifBold,
    SerifItalic,
    Mono,
}

type GlyphKey = (FontStyle, u16, char);

/// Font renderer that loads literary TTF/TTC fonts (Charter, Avenir Next, SF Mono on macOS;
/// EBGaramond & Noto on reMarkable 1), caches rasterized glyphs & metrics for fast ARMv7 redraws,
/// and falls back to a built-in pure-Rust 5x7 bitmap font if no TTF is present.
pub struct TextRenderer {
    sans: Option<Rc<Font>>,
    sans_bold: Option<Rc<Font>>,
    serif: Option<Rc<Font>>,
    serif_bold: Option<Rc<Font>>,
    serif_italic: Option<Rc<Font>>,
    mono: Option<Rc<Font>>,
    math: Option<Rc<Font>>,
    glyph_cache: RefCell<HashMap<GlyphKey, (Metrics, Vec<u8>)>>,
    advance_cache: RefCell<HashMap<GlyphKey, f32>>,
}

impl Default for TextRenderer {
    fn default() -> Self {
        Self::load_system()
    }
}

impl TextRenderer {
    pub fn load_system() -> Self {
        let mut raw_files: HashMap<String, Vec<u8>> = HashMap::new();
        let mut loaded_faces: HashMap<(String, u32), Rc<Font>> = HashMap::new();
        let mut load_first = |candidates: &[(&str, u32)]| -> Option<Rc<Font>> {
            for &(p, idx) in candidates {
                let key = (p.to_string(), idx);
                if let Some(f) = loaded_faces.get(&key) {
                    return Some(Rc::clone(f));
                }
                if !Path::new(p).exists() {
                    continue;
                }
                let bytes_opt = if let Some(b) = raw_files.get(p) {
                    Some(b.as_slice())
                } else if let Ok(b) = std::fs::read(p) {
                    raw_files.insert(p.to_string(), b);
                    raw_files.get(p).map(|v| v.as_slice())
                } else {
                    None
                };
                if let Some(bytes) = bytes_opt {
                    let settings = FontSettings {
                        collection_index: idx,
                        ..FontSettings::default()
                    };
                    if let Ok(raw) = Font::from_bytes(bytes, settings) {
                        let f = Rc::new(raw);
                        loaded_faces.insert(key, Rc::clone(&f));
                        return Some(f);
                    }
                }
            }
            None
        };

        let env_sans = std::env::var("KAINOTE_FONT").ok();
        let env_mono = std::env::var("KAINOTE_MONO_FONT").ok();

        let mut sans_paths: Vec<(&str, u32)> = Vec::new();
        if let Some(ref p) = env_sans {
            sans_paths.push((p.as_str(), 0));
        }
        sans_paths.extend_from_slice(&[
            (
                "/usr/share/fonts/ttf/noto/NotoSans-VariableFont_wdth,wght.ttf",
                0,
            ),
            ("/usr/share/fonts/ttf/noto/NotoSans-Regular.ttf", 0),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", 0),
            ("/mnt/us/kainote/fonts/sans.ttf", 0),
            ("/usr/java/lib/fonts/Amazon-Ember-Regular.ttf", 0),
            ("/usr/java/lib/fonts/AmazonEmber-Regular.ttf", 0),
            ("/usr/java/lib/fonts/Helvetica_LT_65_Medium.ttf", 0),
            ("/System/Library/Fonts/Avenir Next.ttc", 7), // Avenir Next Regular
            ("/System/Library/Fonts/SFNS.ttf", 0),
            ("/System/Library/Fonts/Supplemental/Arial.ttf", 0),
        ]);
        let sans = load_first(&sans_paths);

        let sans_bold = load_first(&[
            ("/usr/share/fonts/ttf/noto/NotoSans-Bold.ttf", 0),
            (
                "/usr/share/fonts/ttf/noto/NotoSans-VariableFont_wdth,wght.ttf",
                0,
            ),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 0),
            ("/mnt/us/kainote/fonts/sans-bold.ttf", 0),
            ("/usr/java/lib/fonts/Amazon-Ember-Bold.ttf", 0),
            ("/usr/java/lib/fonts/AmazonEmber-Bold.ttf", 0),
            ("/usr/java/lib/fonts/Helvetica_LT_75_Bold.ttf", 0),
            ("/System/Library/Fonts/Avenir Next.ttc", 2), // Avenir Next Demi Bold
            ("/System/Library/Fonts/Supplemental/Arial Bold.ttf", 0),
        ]);

        // Matthew Carter's Charter (designed specifically for low/mid-DPI & e-ink reading.)
        let serif = load_first(&[
            (
                "/usr/share/fonts/ttf/ebgaramond/EBGaramond-VariableFont_wght.ttf",
                0,
            ),
            ("/usr/share/fonts/ttf/noto/NotoSerif-Regular.ttf", 0),
            ("/usr/share/fonts/ttf/ebgaramond/EBGaramond-Regular.ttf", 0),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf", 0),
            ("/mnt/us/kainote/fonts/serif.ttf", 0),
            ("/usr/java/lib/fonts/Bookerly-Regular.ttf", 0),
            ("/usr/java/lib/fonts/Caecilia_LT_65_Medium.ttf", 0),
            ("/System/Library/Fonts/Supplemental/Charter.ttc", 0), // Charter Roman
            ("/System/Library/Fonts/NewYork.ttf", 0),
            ("/System/Library/Fonts/Supplemental/Iowan Old Style.ttc", 0),
            ("/System/Library/Fonts/Supplemental/Georgia.ttf", 0),
        ]);

        let serif_bold = load_first(&[
            ("/usr/share/fonts/ttf/noto/NotoSerif-Bold.ttf", 0),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSerif-Bold.ttf", 0),
            ("/mnt/us/kainote/fonts/serif-bold.ttf", 0),
            ("/usr/java/lib/fonts/Bookerly-Bold.ttf", 0),
            ("/usr/java/lib/fonts/Caecilia_LT_75_Bold.ttf", 0),
            ("/System/Library/Fonts/Supplemental/Charter.ttc", 3), // Charter Bold
            ("/System/Library/Fonts/Supplemental/Iowan Old Style.ttc", 1),
            ("/System/Library/Fonts/Supplemental/Georgia Bold.ttf", 0),
        ]);

        let serif_italic = load_first(&[
            (
                "/usr/share/fonts/ttf/ebgaramond/EBGaramond-Italic-VariableFont_wght.ttf",
                0,
            ),
            ("/usr/share/fonts/ttf/noto/NotoSerif-Italic.ttf", 0),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSerif-Italic.ttf", 0),
            ("/mnt/us/kainote/fonts/serif-italic.ttf", 0),
            ("/usr/java/lib/fonts/Bookerly-Italic.ttf", 0),
            ("/usr/java/lib/fonts/Caecilia_LT_66_Medium_Italic.ttf", 0),
            ("/System/Library/Fonts/Supplemental/Charter.ttc", 1), // Charter Italic
            ("/System/Library/Fonts/NewYorkItalic.ttf", 0),
            ("/System/Library/Fonts/Supplemental/Iowan Old Style.ttc", 2),
            ("/System/Library/Fonts/Supplemental/Georgia Italic.ttf", 0),
        ]);

        let mut mono_paths: Vec<(&str, u32)> = Vec::new();
        if let Some(ref p) = env_mono {
            mono_paths.push((p.as_str(), 0));
        }
        mono_paths.extend_from_slice(&[
            (
                "/usr/share/fonts/ttf/noto/NotoSansMono-VariableFont_wdth,wght.ttf",
                0,
            ),
            ("/usr/share/fonts/ttf/noto/NotoMono-Regular.ttf", 0),
            ("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf", 0),
            ("/mnt/us/kainote/fonts/mono.ttf", 0),
            ("/usr/java/lib/fonts/DroidSansMono.ttf", 0),
            ("/System/Library/Fonts/SFNSMono.ttf", 0),
            ("/System/Library/Fonts/Menlo.ttc", 0),
            ("/System/Library/Fonts/Supplemental/Andale Mono.ttf", 0),
        ]);
        let mono = load_first(&mono_paths);
        let math = load_first(&[
            ("/System/Library/Fonts/Supplemental/STIXTwoMath.otf", 0),
            ("/System/Library/Fonts/Supplemental/STIXGeneral.otf", 0),
            ("/usr/share/fonts/opentype/stix/STIXTwoMath-Regular.otf", 0),
        ]);

        Self {
            sans,
            sans_bold,
            serif,
            serif_bold,
            serif_italic,
            mono,
            math,
            glyph_cache: RefCell::new(HashMap::with_capacity(512)),
            advance_cache: RefCell::new(HashMap::with_capacity(512)),
        }
    }

    fn font_for(&self, style: FontStyle) -> Option<&Font> {
        match style {
            FontStyle::Sans => self.sans.as_deref().or(self.serif.as_deref()),
            FontStyle::SansBold => self
                .sans_bold
                .as_deref()
                .or(self.sans.as_deref())
                .or(self.serif.as_deref()),
            FontStyle::Serif => self.serif.as_deref().or(self.sans.as_deref()),
            FontStyle::SerifBold => self
                .serif_bold
                .as_deref()
                .or(self.sans_bold.as_deref())
                .or(self.serif.as_deref()),
            FontStyle::SerifItalic => self
                .serif_italic
                .as_deref()
                .or(self.serif.as_deref())
                .or(self.sans.as_deref()),
            FontStyle::Mono => self.mono.as_deref().or(self.sans.as_deref()),
        }
    }

    #[inline]
    fn resolve_char_font<'a>(&'a self, primary: &'a Font, ch: char) -> &'a Font {
        if primary.lookup_glyph_index(ch) == 0 {
            if let Some(ref mf) = self.math {
                if mf.lookup_glyph_index(ch) != 0 {
                    return mf;
                }
            }
        }
        primary
    }

    pub fn measure_width(&self, text: &str, size_px: f32, style: FontStyle) -> f32 {
        if let Some(font) = self.font_for(style) {
            let size_key = (size_px * 2.0).round() as u16;
            let mut adv_cache = self.advance_cache.borrow_mut();
            if adv_cache.len() > 4096 {
                adv_cache.clear();
            }
            let check_kern = style != FontStyle::Mono;
            let mut width = 0.0f32;
            let mut prev = None;
            for ch in text.chars() {
                let ch_font = self.resolve_char_font(font, ch);
                if check_kern && std::ptr::eq(ch_font, font) {
                    if let Some(p) = prev {
                        if let Some(kern) = font.horizontal_kern(p, ch, size_px) {
                            width += kern;
                        }
                    }
                }
                let adv = *adv_cache
                    .entry((style, size_key, ch))
                    .or_insert_with(|| ch_font.metrics(ch, size_px).advance_width);
                width += adv;
                prev = if std::ptr::eq(ch_font, font) {
                    Some(ch)
                } else {
                    None
                };
            }
            width
        } else {
            let scale = (size_px / 9.0).max(1.0);
            text.chars().count() as f32 * 6.0 * scale
        }
    }

    /// Returns `(ascent, descent)` in pixels for `style` at `size_px`, both positive.
    /// `draw_text` puts the baseline `ascent` below its `y`, and glyphs such as
    /// `g`, `p` and `_` reach down to about `descent` below the baseline.
    pub fn line_metrics(&self, size_px: f32, style: FontStyle) -> (f32, f32) {
        self.font_for(style)
            .and_then(|f| f.horizontal_line_metrics(size_px))
            .map(|m| (m.ascent, -m.descent))
            .unwrap_or((size_px * 0.8, size_px * 0.2))
    }

    /// Draws single-line text with top-left anchor `(x, y)` using the in-memory glyph cache.
    pub fn draw_text(
        &self,
        canvas: &mut Canvas,
        x: i32,
        y: i32,
        text: &str,
        size_px: f32,
        color: u8,
        style: FontStyle,
        clip: Option<Rect>,
    ) -> f32 {
        if let Some(font) = self.font_for(style) {
            let ascent = font
                .horizontal_line_metrics(size_px)
                .map(|m| m.ascent)
                .unwrap_or(size_px * 0.8);
            let baseline_y = y as f32 + ascent;
            let mut pen_x = x as f32;
            let mut prev = None;
            let size_key = (size_px * 2.0).round() as u16;

            let min_x = x.max(0) as u32;
            let min_y = y.max(0) as u32;
            let mut max_x = min_x;
            let mut max_y = min_y;

            let mut cache = self.glyph_cache.borrow_mut();
            // Cap cache memory gracefully on 512 MB rM1.
            if cache.len() > 2400 {
                cache.clear();
            }

            let check_kern = style != FontStyle::Mono;
            for ch in text.chars() {
                let ch_font = self.resolve_char_font(font, ch);
                if check_kern && std::ptr::eq(ch_font, font) {
                    if let Some(p) = prev {
                        if let Some(kern) = font.horizontal_kern(p, ch, size_px) {
                            pen_x += kern;
                        }
                    }
                }
                let key = (style, size_key, ch);
                let (metrics, bitmap) = cache
                    .entry(key)
                    .or_insert_with(|| ch_font.rasterize(ch, size_px));

                let gx = pen_x.round() as i32 + metrics.xmin;
                let gy = baseline_y.round() as i32 - metrics.height as i32 - metrics.ymin;
                let mw = metrics.width;
                let mh = metrics.height;

                for row in 0..mh {
                    let py = gy + row as i32;
                    if py < 0 || py >= canvas.height as i32 {
                        continue;
                    }
                    let row_off = row * mw;
                    for col in 0..mw {
                        let px = gx + col as i32;
                        if px < 0 || px >= canvas.width as i32 {
                            continue;
                        }
                        if let Some(c) = clip {
                            if !c.contains(px as u32, py as u32) {
                                continue;
                            }
                        }
                        let alpha = bitmap[row_off + col];
                        if alpha > 8 {
                            canvas.blend_pixel_raw(px as u32, py as u32, color, alpha);
                            max_x = max_x.max(px as u32 + 1);
                            max_y = max_y.max(py as u32 + 1);
                        }
                    }
                }
                pen_x += metrics.advance_width;
                prev = if std::ptr::eq(ch_font, font) {
                    Some(ch)
                } else {
                    None
                };
            }
            if max_x > min_x && max_y > min_y {
                canvas.mark_dirty(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y));
            }
            pen_x - x as f32
        } else {
            draw_bitmap_fallback(canvas, x, y, text, size_px, color, clip)
        }
    }

    pub fn fit_text(&self, text: &str, size_px: f32, style: FontStyle, max_width: f32) -> String {
        if self.measure_width(text, size_px, style) <= max_width {
            return text.to_string();
        }
        let ell = "...";
        let ell_w = self.measure_width(ell, size_px, style);
        let mut out = String::new();
        for ch in text.chars() {
            out.push(ch);
            if self.measure_width(&out, size_px, style) + ell_w > max_width {
                out.pop();
                break;
            }
        }
        out.push_str(ell);
        out
    }

    pub fn wrap_text(
        &self,
        text: &str,
        size_px: f32,
        style: FontStyle,
        max_width: f32,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        for raw_line in text.split('\n') {
            if raw_line.trim().is_empty() {
                lines.push(String::new());
                continue;
            }
            let mut cur = String::new();
            for word in raw_line.split_whitespace() {
                if cur.is_empty() {
                    if self.measure_width(word, size_px, style) <= max_width {
                        cur.push_str(word);
                    } else {
                        for ch in word.chars() {
                            let mut probe = cur.clone();
                            probe.push(ch);
                            if !cur.is_empty()
                                && self.measure_width(&probe, size_px, style) > max_width
                            {
                                lines.push(cur);
                                cur = ch.to_string();
                            } else {
                                cur.push(ch);
                            }
                        }
                    }
                } else {
                    let mut probe = cur.clone();
                    probe.push(' ');
                    probe.push_str(word);
                    if self.measure_width(&probe, size_px, style) <= max_width {
                        cur = probe;
                    } else {
                        lines.push(cur);
                        cur = word.to_string();
                    }
                }
            }
            if !cur.is_empty() {
                lines.push(cur);
            }
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }
}

/// Tiny pure-Rust 5x7 fallback bitmap font for headless / fontless environments.
fn draw_bitmap_fallback(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    text: &str,
    size_px: f32,
    color: u8,
    clip: Option<Rect>,
) -> f32 {
    let scale = (size_px / 9.0).round().max(1.0) as i32;
    let mut cx = x;
    for ch in text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            let py = y + ry as i32 * scale + sy;
                            if px >= 0 && py >= 0 {
                                let ux = px as u32;
                                let uy = py as u32;
                                if clip.map(|c| c.contains(ux, uy)).unwrap_or(true) {
                                    canvas.set_pixel_raw(ux, uy, color);
                                }
                            }
                        }
                    }
                }
            }
        }
        cx += 6 * scale;
    }
    let w = (cx - x).max(0) as u32;
    let h = (7 * scale).max(0) as u32;
    if x >= 0 && y >= 0 && w > 0 && h > 0 {
        canvas.mark_dirty(Rect::new(x as u32, y as u32, w, h));
    }
    (cx - x) as f32
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b11100,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000,
        ],
        ':' => [
            0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        '?' => [
            0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
        '!' => [
            0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
        '/' => [
            0b00001, 0b00010, 0b00100, 0b00100, 0b01000, 0b10000, 0b00000,
        ],
        '>' => [
            0b10000, 0b01000, 0b00100, 0b00010, 0b00100, 0b01000, 0b10000,
        ],
        '<' => [
            0b00001, 0b00010, 0b00100, 0b01000, 0b00100, 0b00010, 0b00001,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        '[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        ']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        '_' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
        ],
        ' ' => [0b00000; 7],
        _ => [
            0b01110, 0b10001, 0b00010, 0b00100, 0b00000, 0b00100, 0b00000,
        ],
    }
}
