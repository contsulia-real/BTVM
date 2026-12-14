use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::TextMetrics;

#[derive(Clone, Debug)]
pub struct RasterizedText {
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DecodedTextStyle {
    pub family: u8,
    pub weight: u8,
    pub flags: u8,
    pub letter_spacing_twentieth_px: i16,
}

impl DecodedTextStyle {
    pub fn decode(style: u32) -> Self {
        let family = (style % 8) as u8;
        let weight = ((style / 8) % 8) as u8;
        let flags = ((style / 64) % 16) as u8;
        let ls_code = ((style / 1024) % 256) as i16;
        let letter_spacing_twentieth_px = if ls_code == 0 {
            0
        } else if ls_code <= 127 {
            ls_code
        } else {
            -(ls_code - 128)
        };
        Self {
            family,
            weight,
            flags,
            letter_spacing_twentieth_px,
        }
    }

    pub fn letter_spacing_px(self) -> f32 {
        f32::from(self.letter_spacing_twentieth_px) * 0.05
    }

    pub fn has_underline(self) -> bool {
        (self.flags & 2) != 0
    }

    pub fn has_strikethrough(self) -> bool {
        (self.flags & 4) != 0
    }
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct TextCacheKey {
    text: String,
    size_px: u32,
    rgba: u32,
    style: u32,
}

const MAX_CACHE_ENTRIES: usize = 512;

/// Host-side font loader and glyph rasterizer backed by `fontdue` with 8x8 ASCII fallback.
pub struct FontCache {
    sans_regular: Vec<fontdue::Font>,
    sans_medium: Vec<fontdue::Font>,
    sans_bold: Vec<fontdue::Font>,
    display_regular: Vec<fontdue::Font>,
    display_medium: Vec<fontdue::Font>,
    display_bold: Vec<fontdue::Font>,
    mono_regular: Vec<fontdue::Font>,
    mono_bold: Vec<fontdue::Font>,
    fallback_cjk: Vec<fontdue::Font>,
    raster_cache: HashMap<TextCacheKey, RasterizedText>,
}

impl Default for FontCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FontCache {
    pub fn new() -> Self {
        let sans_regular = load_fonts(sans_regular_paths(), 2);
        let sans_medium = load_fonts(sans_medium_paths(), 2);
        let sans_bold = load_fonts(sans_bold_paths(), 2);
        let display_regular = load_fonts(display_regular_paths(), 2);
        let display_medium = load_fonts(display_medium_paths(), 2);
        let display_bold = load_fonts(display_bold_paths(), 2);
        let mono_regular = load_fonts(mono_regular_paths(), 2);
        let mono_bold = load_fonts(mono_bold_paths(), 2);
        let fallback_cjk = load_fonts(cjk_fallback_paths(), 2);
        Self {
            sans_regular,
            sans_medium,
            sans_bold,
            display_regular,
            display_medium,
            display_bold,
            mono_regular,
            mono_bold,
            fallback_cjk,
            raster_cache: HashMap::new(),
        }
    }

    pub fn measure_text(&mut self, text: &str, size_px: u32, style: u32) -> TextMetrics {
        let size = size_px.clamp(1, 512);
        let spec = DecodedTextStyle::decode(style);
        let px = size as f32;
        let base_font = self
            .primary_pool(spec)
            .first()
            .or_else(|| self.sans_regular.first())
            .or_else(|| self.fallback_cjk.first());
        let line_h = if !self.has_any_font() {
            let scale = (size / 8).max(1);
            i64::from(8 * scale).max(i64::from(size))
        } else {
            base_font
                .and_then(|f| f.horizontal_line_metrics(px))
                .map(|m| m.new_line_size.ceil() as i64)
                .unwrap_or((px * 1.25).ceil() as i64)
                .max(i64::from(size))
        };
        if text.is_empty() {
            return TextMetrics {
                width_px: 0,
                height_px: line_h,
            };
        }
        let ls = spec.letter_spacing_px();
        let chars: Vec<char> = text.chars().collect();
        if !self.has_any_font() {
            let scale = (size / 8).max(1);
            let base_w = (chars.len() as f32) * (8 * scale) as f32;
            let extra = if chars.len() > 1 {
                (chars.len() - 1) as f32 * ls
            } else {
                0.0
            };
            return TextMetrics {
                width_px: (base_w + extra).ceil().max(0.0) as i64,
                height_px: line_h,
            };
        }

        let mut total_w = 0.0_f32;
        for (idx, &ch) in chars.iter().enumerate() {
            if let Some(font) = self.pick_font(ch, spec) {
                let (metrics, _) = font.rasterize(ch, px);
                total_w += metrics.advance_width.max(metrics.width as f32);
            } else {
                total_w += px * 0.6;
            }
            if idx + 1 < chars.len() {
                total_w += ls;
            }
        }
        TextMetrics {
            width_px: total_w.ceil().max(0.0) as i64,
            height_px: line_h,
        }
    }

    pub fn rasterize_text(
        &mut self,
        text: &str,
        size_px: u32,
        rgba: u32,
        style: u32,
    ) -> RasterizedText {
        let size = size_px.clamp(1, 512);
        let key = TextCacheKey {
            text: text.to_string(),
            size_px: size,
            rgba,
            style,
        };
        if let Some(cached) = self.raster_cache.get(&key) {
            return cached.clone();
        }
        if self.raster_cache.len() >= MAX_CACHE_ENTRIES {
            self.raster_cache.clear();
        }

        let spec = DecodedTextStyle::decode(style);
        let built = if !self.has_any_font() {
            rasterize_fallback_ascii(text, size, rgba, spec)
        } else {
            self.rasterize_fontdue(text, size, rgba, spec)
        };
        self.raster_cache.insert(key, built.clone());
        built
    }

    fn has_any_font(&self) -> bool {
        !self.sans_regular.is_empty()
            || !self.display_regular.is_empty()
            || !self.mono_regular.is_empty()
            || !self.fallback_cjk.is_empty()
    }

    fn primary_pool(&self, spec: DecodedTextStyle) -> &[fontdue::Font] {
        let semibold = spec.weight == 1 || spec.weight == 2;
        let bold = spec.weight >= 3;
        match spec.family {
            1 => {
                if bold && !self.display_bold.is_empty() {
                    &self.display_bold
                } else if semibold && !self.display_medium.is_empty() {
                    &self.display_medium
                } else if !self.display_regular.is_empty() {
                    &self.display_regular
                } else if semibold && !self.sans_medium.is_empty() {
                    &self.sans_medium
                } else if bold && !self.sans_bold.is_empty() {
                    &self.sans_bold
                } else {
                    &self.sans_regular
                }
            }
            2 => {
                if bold && !self.mono_bold.is_empty() {
                    &self.mono_bold
                } else if !self.mono_regular.is_empty() {
                    &self.mono_regular
                } else {
                    &self.sans_regular
                }
            }
            _ => {
                if bold && !self.sans_bold.is_empty() {
                    &self.sans_bold
                } else if semibold && !self.sans_medium.is_empty() {
                    &self.sans_medium
                } else {
                    &self.sans_regular
                }
            }
        }
    }

    fn pick_font(&self, ch: char, spec: DecodedTextStyle) -> Option<&fontdue::Font> {
        let primary = self.primary_pool(spec);
        for font in primary {
            if font.lookup_glyph_index(ch) != 0 {
                return Some(font);
            }
        }
        for font in &self.sans_regular {
            if font.lookup_glyph_index(ch) != 0 {
                return Some(font);
            }
        }
        for font in &self.fallback_cjk {
            if font.lookup_glyph_index(ch) != 0 {
                return Some(font);
            }
        }
        primary
            .first()
            .or_else(|| self.sans_regular.first())
            .or_else(|| self.fallback_cjk.first())
    }

    fn rasterize_fontdue(
        &self,
        text: &str,
        size_px: u32,
        rgba: u32,
        spec: DecodedTextStyle,
    ) -> RasterizedText {
        if text.is_empty() {
            return RasterizedText {
                width: 1,
                height: 1,
                rgba8: vec![0, 0, 0, 0],
            };
        }
        let px = size_px as f32;
        let base_font = self
            .primary_pool(spec)
            .first()
            .or_else(|| self.sans_regular.first())
            .or_else(|| self.fallback_cjk.first());
        let line_metrics = base_font.and_then(|f| f.horizontal_line_metrics(px));
        let ascent = line_metrics
            .map(|m| m.ascent.ceil() as i32)
            .unwrap_or((px * 0.85).ceil() as i32);
        let descent = line_metrics
            .map(|m| m.descent.floor() as i32)
            .unwrap_or(-((px * 0.2).ceil() as i32));
        let line_h = line_metrics
            .map(|m| m.new_line_size.ceil() as i32)
            .unwrap_or((px * 1.25).ceil() as i32)
            .max(size_px as i32);
        let baseline_y = ((line_h - (ascent - descent)).max(0) / 2) + ascent;

        let chars: Vec<char> = text.chars().collect();
        let ls = spec.letter_spacing_px();
        let mut glyphs = Vec::with_capacity(chars.len());
        let mut cursor_x = 0.0_f32;
        for (idx, &ch) in chars.iter().enumerate() {
            if let Some(font) = self.pick_font(ch, spec) {
                let (metrics, cov) = font.rasterize(ch, px);
                let gx = cursor_x.round() as i32 + metrics.xmin;
                let gy = baseline_y - metrics.ymin - (metrics.height as i32);
                cursor_x += metrics.advance_width.max(1.0);
                glyphs.push((gx, gy, metrics, cov));
            } else {
                cursor_x += px * 0.6;
            }
            if idx + 1 < chars.len() {
                cursor_x = (cursor_x + ls).max(0.0);
            }
        }

        let width = (cursor_x.ceil() as i32).max(1) as u32;
        let height = line_h.max(1) as u32;
        let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
        let [r, g, b, base_a] = rgba.to_be_bytes();

        for (gx, gy, metrics, cov) in glyphs {
            for row in 0..metrics.height {
                let py = gy + row as i32;
                if py < 0 || py >= height as i32 {
                    continue;
                }
                for col in 0..metrics.width {
                    let px_i = gx + col as i32;
                    if px_i < 0 || px_i >= width as i32 {
                        continue;
                    }
                    let alpha = cov[row * metrics.width + col];
                    if alpha == 0 {
                        continue;
                    }
                    let src_a = (u16::from(alpha) * u16::from(base_a)) / 255;
                    let idx = ((py as usize) * (width as usize) + (px_i as usize)) * 4;
                    let dst_a = u16::from(buf[idx + 3]);
                    let out_a = (src_a + (dst_a * (255 - src_a)) / 255).min(255) as u8;
                    buf[idx] = r;
                    buf[idx + 1] = g;
                    buf[idx + 2] = b;
                    buf[idx + 3] = out_a;
                }
            }
        }

        draw_decorations(&mut buf, width, height, baseline_y, size_px, rgba, spec);

        RasterizedText {
            width,
            height,
            rgba8: buf,
        }
    }
}

fn draw_decorations(
    buf: &mut [u8],
    width: u32,
    height: u32,
    ascent: i32,
    size_px: u32,
    rgba: u32,
    spec: DecodedTextStyle,
) {
    let [r, g, b, a] = rgba.to_be_bytes();
    let thickness = (size_px / 14).max(1) as i32;
    if spec.has_underline() {
        let y0 = (ascent + 2).clamp(0, height as i32 - 1);
        draw_hline(buf, width, height, y0, thickness, [r, g, b, a]);
    }
    if spec.has_strikethrough() {
        let y0 = (ascent - (size_px as i32 / 3)).clamp(0, height as i32 - 1);
        draw_hline(buf, width, height, y0, thickness, [r, g, b, a]);
    }
}

fn draw_hline(buf: &mut [u8], width: u32, height: u32, y0: i32, thickness: i32, rgba: [u8; 4]) {
    for dy in 0..thickness {
        let py = y0 + dy;
        if py < 0 || py >= height as i32 {
            continue;
        }
        for px in 0..width as usize {
            let idx = ((py as usize) * (width as usize) + px) * 4;
            if rgba[3] > buf[idx + 3] {
                buf[idx] = rgba[0];
                buf[idx + 1] = rgba[1];
                buf[idx + 2] = rgba[2];
                buf[idx + 3] = rgba[3];
            }
        }
    }
}

fn load_fonts(paths: &[&str], limit: usize) -> Vec<fontdue::Font> {
    let mut out = Vec::new();
    for path in paths {
        let p = Path::new(path);
        if p.is_file()
            && let Ok(bytes) = fs::read(p)
            && let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
        {
            out.push(font);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn sans_regular_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\SplineSans-Regular.ttf",
        "C:\\Windows\\Fonts\\segoeui.ttf",
        "C:\\Windows\\Fonts\\arial.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ]
}

fn sans_medium_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\SplineSans-Medium.ttf",
        "C:\\Windows\\Fonts\\seguisb.ttf",
        "C:\\Windows\\Fonts\\segoeuib.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ]
}

fn sans_bold_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\SplineSans-SemiBold.ttf",
        "C:\\Windows\\Fonts\\segoeuib.ttf",
        "C:\\Windows\\Fonts\\arialbd.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    ]
}

fn display_regular_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\Sora-SemiBold.ttf",
        "C:\\Windows\\Fonts\\Sora-Regular.ttf",
        "C:\\Windows\\Fonts\\seguisb.ttf",
        "C:\\Windows\\Fonts\\segoeui.ttf",
    ]
}

fn display_medium_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\Sora-SemiBold.ttf",
        "C:\\Windows\\Fonts\\seguisb.ttf",
        "C:\\Windows\\Fonts\\segoeuib.ttf",
    ]
}

fn display_bold_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\Sora-Bold.ttf",
        "C:\\Windows\\Fonts\\Sora-SemiBold.ttf",
        "C:\\Windows\\Fonts\\segoeuib.ttf",
        "C:\\Windows\\Fonts\\arialbd.ttf",
    ]
}

fn mono_regular_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\JetBrainsMono-Medium.ttf",
        "C:\\Windows\\Fonts\\JetBrainsMono-Regular.ttf",
        "C:\\Windows\\Fonts\\consola.ttf",
        "/System/Library/Fonts/Menlo.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ]
}

fn mono_bold_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\JetBrainsMono-Bold.ttf",
        "C:\\Windows\\Fonts\\consolab.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
    ]
}

fn cjk_fallback_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\msyh.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    ]
}

fn rasterize_fallback_ascii(
    text: &str,
    size_px: u32,
    rgba: u32,
    spec: DecodedTextStyle,
) -> RasterizedText {
    let scale = (size_px / 8).max(1) as usize;
    let chars: Vec<char> = text.chars().collect();
    let w = (chars.len() * 8 * scale).max(1);
    let h = (8 * scale).max(1);
    let mut buf = vec![0u8; w * h * 4];
    let [r, g, b, a] = rgba.to_be_bytes();

    for (ci, ch) in chars.into_iter().enumerate() {
        let bits = ascii_glyph_8x8(ch);
        for (row, &row_bits) in bits.iter().enumerate() {
            for col in 0..8 {
                if (row_bits >> (7 - col)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = ci * 8 * scale + col * scale + sx;
                            let py = row * scale + sy;
                            let idx = (py * w + px) * 4;
                            buf[idx] = r;
                            buf[idx + 1] = g;
                            buf[idx + 2] = b;
                            buf[idx + 3] = a;
                        }
                    }
                }
            }
        }
    }
    draw_decorations(
        &mut buf,
        w as u32,
        h as u32,
        (7 * scale) as i32,
        size_px,
        rgba,
        spec,
    );

    RasterizedText {
        width: w as u32,
        height: h as u32,
        rgba8: buf,
    }
}

fn ascii_glyph_8x8(ch: char) -> [u8; 8] {
    match ch {
        ' ' => [0x00; 8],
        '0'..='9' => [0x3C, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x3C, 0x00],
        'A'..='Z' | 'a'..='z' => [0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00],
        ':' => [0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
        _ => [0x7E, 0x42, 0x42, 0x42, 0x42, 0x42, 0x7E, 0x00],
    }
}
