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
    fonts: Vec<fontdue::Font>,
    raster_cache: HashMap<TextCacheKey, RasterizedText>,
}

impl Default for FontCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FontCache {
    pub fn new() -> Self {
        let mut fonts = Vec::new();
        for path in candidate_font_paths() {
            let p = Path::new(path);
            if p.is_file()
                && let Ok(bytes) = fs::read(p)
                && let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
            {
                fonts.push(font);
                if fonts.len() >= 3 {
                    break;
                }
            }
        }
        Self {
            fonts,
            raster_cache: HashMap::new(),
        }
    }

    pub fn measure_text(&mut self, text: &str, size_px: u32, _style: u32) -> TextMetrics {
        let size = size_px.clamp(1, 512);
        if text.is_empty() {
            return TextMetrics {
                width_px: 0,
                height_px: i64::from(size),
            };
        }
        if self.fonts.is_empty() {
            let scale = (size / 8).max(1);
            let w = (text.chars().count() as i64) * i64::from(8 * scale);
            let h = i64::from(8 * scale).max(i64::from(size));
            return TextMetrics {
                width_px: w,
                height_px: h,
            };
        }

        let px = size as f32;
        let mut total_w = 0.0_f32;
        let mut max_h = px;
        for ch in text.chars() {
            if let Some((font, _)) = self.pick_font(ch) {
                let (metrics, _) = font.rasterize(ch, px);
                total_w += metrics.advance_width.max(metrics.width as f32);
                max_h = max_h.max(metrics.height as f32);
            } else {
                total_w += px * 0.6;
            }
        }
        TextMetrics {
            width_px: total_w.ceil() as i64,
            height_px: max_h.ceil() as i64,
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

        let built = if self.fonts.is_empty() {
            rasterize_fallback_ascii(text, size, rgba)
        } else {
            self.rasterize_fontdue(text, size, rgba)
        };
        self.raster_cache.insert(key, built.clone());
        built
    }

    fn pick_font(&self, ch: char) -> Option<(&fontdue::Font, usize)> {
        for (idx, font) in self.fonts.iter().enumerate() {
            if font.lookup_glyph_index(ch) != 0 {
                return Some((font, idx));
            }
        }
        self.fonts.first().map(|f| (f, 0))
    }

    fn rasterize_fontdue(&self, text: &str, size_px: u32, rgba: u32) -> RasterizedText {
        if text.is_empty() {
            return RasterizedText {
                width: 1,
                height: 1,
                rgba8: vec![0, 0, 0, 0],
            };
        }
        let px = size_px as f32;
        let ascent = self.fonts[0]
            .horizontal_line_metrics(px)
            .map(|m| m.ascent.ceil() as i32)
            .unwrap_or((px * 0.85).ceil() as i32);
        let line_h = self.fonts[0]
            .horizontal_line_metrics(px)
            .map(|m| m.new_line_size.ceil() as i32)
            .unwrap_or((px * 1.25).ceil() as i32)
            .max(size_px as i32);

        let mut glyphs = Vec::with_capacity(text.chars().count());
        let mut cursor_x = 0.0_f32;
        for ch in text.chars() {
            if let Some((font, _)) = self.pick_font(ch) {
                let (metrics, cov) = font.rasterize(ch, px);
                let gx = cursor_x.round() as i32 + metrics.xmin;
                let gy = ascent - metrics.ymin - (metrics.height as i32);
                cursor_x += metrics.advance_width.max(1.0);
                glyphs.push((gx, gy, metrics, cov));
            } else {
                cursor_x += px * 0.6;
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
                    let final_a = ((u16::from(alpha) * u16::from(base_a)) / 255) as u8;
                    let idx = ((py as usize) * (width as usize) + (px_i as usize)) * 4;
                    if final_a > buf[idx + 3] {
                        buf[idx] = r;
                        buf[idx + 1] = g;
                        buf[idx + 2] = b;
                        buf[idx + 3] = final_a;
                    }
                }
            }
        }

        RasterizedText {
            width,
            height,
            rgba8: buf,
        }
    }
}

fn candidate_font_paths() -> &'static [&'static str] {
    &[
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\segoeui.ttf",
        "C:\\Windows\\Fonts\\arial.ttf",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Helvetica.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ]
}

fn rasterize_fallback_ascii(text: &str, size_px: u32, rgba: u32) -> RasterizedText {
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
