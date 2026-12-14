use std::collections::HashMap;
use std::ops::Range;

use crate::font::FontCache;
use crate::{DrawCmd, GuiError};

use super::pipeline::{create_rgba_texture, intersect_rect, rgba_to_f32, rgba_to_wgpu_color};
use super::{GpuTextKey, GpuTexture, ShapeInstance, TexInstance};

const MAX_GPU_TEXT_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug)]
pub(super) struct ClipEntry {
    pub rect: [f32; 4],
    pub radius: f32,
}

#[derive(Default)]
pub(super) struct RenderScratch {
    pub clip_stack: Vec<ClipEntry>,
    pub shapes: Vec<ShapeInstance>,
    pub tex_quads: Vec<TexInstance>,
    pub text_keys: Vec<GpuTextKey>,
    pub batches: Vec<DrawBatch>,
    pub root_corner_radius: f32,
}

pub(super) enum DrawBatch {
    Shapes(Range<u32>),
    Texture {
        tex_key: TextureRef,
        instance_idx: u32,
    },
}

pub(super) enum TextureRef {
    User(i64),
    Cached(usize),
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_commands(
    cmds: &[DrawCmd],
    surf_w: f32,
    surf_h: f32,
    scale: f32,
    clear_color: &mut wgpu::Color,
    reset_clip: bool,
    allow_clear: bool,
    textures: &HashMap<i64, GpuTexture>,
    text_cache: &mut HashMap<GpuTextKey, GpuTexture>,
    scratch: &mut RenderScratch,
    fonts: &mut FontCache,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tex_layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
) -> Result<(), GuiError> {
    if reset_clip {
        scratch.clip_stack.clear();
        scratch.clip_stack.push(ClipEntry {
            rect: [0.0, 0.0, surf_w, surf_h],
            radius: 0.0,
        });
    }
    let clip_stack = &mut scratch.clip_stack;
    let shapes = &mut scratch.shapes;
    let tex_quads = &mut scratch.tex_quads;
    let text_keys = &mut scratch.text_keys;
    let batches = &mut scratch.batches;

    for cmd in cmds {
        let clip = *clip_stack.last().unwrap_or(&ClipEntry {
            rect: [0.0, 0.0, surf_w, surf_h],
            radius: 0.0,
        });
        match cmd {
            DrawCmd::Clear { rgba } => {
                if allow_clear {
                    *clear_color = rgba_to_wgpu_color(*rgba);
                    shapes.clear();
                    tex_quads.clear();
                    text_keys.clear();
                    batches.clear();
                } else {
                    push_shape(
                        shapes,
                        batches,
                        ShapeInstance {
                            rect: [0.0, 0.0, surf_w, surf_h],
                            clip: clip.rect,
                            color: rgba_to_f32(*rgba),
                            color2: [0.0; 4],
                            params: [0.0, 0.0, 0.0, clip.radius],
                            extra: [0.0; 4],
                        },
                    );
                }
            }
            DrawCmd::PushClip { x, y, w, h } => {
                let next = intersect_rect(clip.rect, [*x as f32, *y as f32, *w as f32, *h as f32]);
                clip_stack.push(ClipEntry {
                    rect: next,
                    radius: 0.0,
                });
            }
            DrawCmd::PushRoundedClip { x, y, w, h, radius } => {
                if clip_stack.len() == 1
                    && *x <= 0
                    && *y <= 0
                    && (*w as f32) >= surf_w - 1.0
                    && (*h as f32) >= surf_h - 1.0
                {
                    scratch.root_corner_radius = (*radius).max(0) as f32;
                }
                let next = intersect_rect(clip.rect, [*x as f32, *y as f32, *w as f32, *h as f32]);
                clip_stack.push(ClipEntry {
                    rect: next,
                    radius: (*radius).max(0) as f32,
                });
            }
            DrawCmd::PopClip => {
                if clip_stack.len() > 1 {
                    clip_stack.pop();
                }
            }
            DrawCmd::FillRect {
                x,
                y,
                w,
                h,
                rgba,
                radius,
            } => {
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [*x as f32, *y as f32, *w as f32, *h as f32],
                        clip: clip.rect,
                        color: rgba_to_f32(*rgba),
                        color2: [0.0; 4],
                        params: [0.0, *radius as f32, 0.0, clip.radius],
                        extra: [0.0; 4],
                    },
                );
            }
            DrawCmd::StrokeRect {
                x,
                y,
                w,
                h,
                rgba,
                thickness,
                radius,
            } => {
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [*x as f32, *y as f32, *w as f32, *h as f32],
                        clip: clip.rect,
                        color: rgba_to_f32(*rgba),
                        color2: [0.0; 4],
                        params: [1.0, *radius as f32, (*thickness).max(1) as f32, clip.radius],
                        extra: [0.0; 4],
                    },
                );
            }
            DrawCmd::Line {
                x1,
                y1,
                x2,
                y2,
                rgba,
                thickness,
            } => {
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [*x1 as f32, *y1 as f32, *x2 as f32, *y2 as f32],
                        clip: clip.rect,
                        color: rgba_to_f32(*rgba),
                        color2: [0.0; 4],
                        params: [2.0, 0.0, (*thickness).max(1) as f32, clip.radius],
                        extra: [0.0; 4],
                    },
                );
            }
            DrawCmd::BoxShadow {
                x,
                y,
                w,
                h,
                rgba,
                radius,
                blur_px,
                spread_px,
                offset_y,
            } => {
                let sp = *spread_px as f32;
                let rx = *x as f32 - sp;
                let ry = *y as f32 + *offset_y as f32 - sp;
                let rw = (*w as f32 + sp * 2.0).max(0.0);
                let rh = (*h as f32 + sp * 2.0).max(0.0);
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [rx, ry, rw, rh],
                        clip: clip.rect,
                        color: rgba_to_f32(*rgba),
                        color2: [0.0; 4],
                        params: [
                            3.0,
                            (*radius).max(0) as f32,
                            (*blur_px).max(1) as f32,
                            clip.radius,
                        ],
                        extra: [0.0; 4],
                    },
                );
            }
            DrawCmd::BackdropBlurRect {
                x,
                y,
                w,
                h,
                radius,
                blur_px,
                saturate_milli,
                tint_rgba,
                border_rgba,
            } => {
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [*x as f32, *y as f32, *w as f32, *h as f32],
                        clip: clip.rect,
                        color: rgba_to_f32(*tint_rgba),
                        color2: rgba_to_f32(*border_rgba),
                        params: [
                            6.0,
                            (*radius).max(0) as f32,
                            (*blur_px).max(0) as f32,
                            clip.radius,
                        ],
                        extra: [(*saturate_milli).max(0) as f32 / 1000.0, 0.0, 0.0, 0.0],
                    },
                );
            }
            DrawCmd::FillLinearGradient {
                x,
                y,
                w,
                h,
                rgba_start,
                rgba_end,
                angle_deg_milli,
                radius,
            } => {
                let rad = (*angle_deg_milli as f32 / 1000.0).to_radians();
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [*x as f32, *y as f32, *w as f32, *h as f32],
                        clip: clip.rect,
                        color: rgba_to_f32(*rgba_start),
                        color2: rgba_to_f32(*rgba_end),
                        params: [4.0, (*radius).max(0) as f32, rad, clip.radius],
                        extra: [0.0; 4],
                    },
                );
            }
            DrawCmd::Arc {
                cx,
                cy,
                radius,
                start_deg_milli,
                sweep_deg_milli,
                rgba,
                thickness,
                cap_round,
            } => {
                let r = (*radius).max(1) as f32;
                let t = (*thickness).max(1) as f32;
                let start_rad = (*start_deg_milli as f32 / 1000.0).to_radians();
                let sweep_rad = (*sweep_deg_milli as f32 / 1000.0).to_radians();
                push_shape(
                    shapes,
                    batches,
                    ShapeInstance {
                        rect: [*cx as f32 - r, *cy as f32 - r, r * 2.0, r * 2.0],
                        clip: clip.rect,
                        color: rgba_to_f32(*rgba),
                        color2: [0.0; 4],
                        params: [5.0, r, t, clip.radius],
                        extra: [
                            start_rad,
                            sweep_rad,
                            if *cap_round { 1.0 } else { 0.0 },
                            0.0,
                        ],
                    },
                );
            }
            DrawCmd::DrawText {
                x,
                y,
                text,
                size_px,
                rgba,
                style,
            } => {
                if text.is_empty() {
                    continue;
                }
                let phys_size =
                    (((*size_px).clamp(1, 512) as f32 * scale).round() as u32).clamp(1, 512);
                let key = GpuTextKey {
                    text: text.clone(),
                    size_px: phys_size,
                    rgba: *rgba,
                    style: *style,
                };
                if !text_cache.contains_key(&key) {
                    if text_cache.len() >= MAX_GPU_TEXT_CACHE_ENTRIES {
                        text_cache.clear();
                    }
                    let raster = fonts.rasterize_text(text, phys_size, *rgba, *style);
                    let gpu_tex = create_rgba_texture(
                        device,
                        queue,
                        tex_layout,
                        sampler,
                        raster.width,
                        raster.height,
                        &raster.rgba8,
                    );
                    text_cache.insert(key.clone(), gpu_tex);
                }
                let snap_x = (*x as f32 * scale).round() / scale;
                let snap_y = (*y as f32 * scale).round() / scale;
                let gpu_tex = &text_cache[&key];
                let t_idx = text_keys.len();
                text_keys.push(key);
                let q_idx = tex_quads.len() as u32;
                tex_quads.push(TexInstance {
                    dst_rect: [
                        snap_x,
                        snap_y,
                        gpu_tex.width as f32 / scale,
                        gpu_tex.height as f32 / scale,
                    ],
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                    clip: clip.rect,
                    clip_params: [clip.radius, 0.0, 0.0, 0.0],
                });
                batches.push(DrawBatch::Texture {
                    tex_key: TextureRef::Cached(t_idx),
                    instance_idx: q_idx,
                });
            }
            DrawCmd::BlitTexture {
                tex_id,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                src_x,
                src_y,
                src_w,
                src_h,
            } => {
                let Some(tex) = textures.get(tex_id) else {
                    return Err(GuiError::BadHandle);
                };
                let tw = tex.width.max(1) as f32;
                let th = tex.height.max(1) as f32;
                let sx = (*src_x).max(0) as f32;
                let sy = (*src_y).max(0) as f32;
                let sw = if *src_w <= 0 { tw } else { *src_w as f32 };
                let sh = if *src_h <= 0 { th } else { *src_h as f32 };
                let q_idx = tex_quads.len() as u32;
                tex_quads.push(TexInstance {
                    dst_rect: [*dst_x as f32, *dst_y as f32, *dst_w as f32, *dst_h as f32],
                    uv_rect: [sx / tw, sy / th, (sx + sw) / tw, (sy + sh) / th],
                    clip: clip.rect,
                    clip_params: [clip.radius, 0.0, 0.0, 0.0],
                });
                batches.push(DrawBatch::Texture {
                    tex_key: TextureRef::User(*tex_id),
                    instance_idx: q_idx,
                });
            }
        }
    }
    Ok(())
}

fn push_shape(shapes: &mut Vec<ShapeInstance>, batches: &mut Vec<DrawBatch>, inst: ShapeInstance) {
    let idx = shapes.len() as u32;
    shapes.push(inst);
    if let Some(DrawBatch::Shapes(range)) = batches.last_mut()
        && range.end == idx
    {
        range.end += 1;
        return;
    }
    batches.push(DrawBatch::Shapes(idx..(idx + 1)));
}
