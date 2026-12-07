use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;
use winit::window::Window;

use crate::font::FontCache;
use crate::{DrawCmd, GuiError, TextureUpload};

mod pipeline;
use pipeline::{
    build_pipelines, create_rgba_texture, intersect_rect, is_srgb_format, rgba_to_f32,
    rgba_to_wgpu_color,
};

const MAX_TEXTURES_PER_WINDOW: usize = 2048;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct GlobalsUniform {
    pub screen_size: [f32; 2],
    pub _pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct ShapeInstance {
    pub rect: [f32; 4],   // x, y, w, h (or x1, y1, x2, y2 for Line)
    pub clip: [f32; 4],   // cx, cy, cw, ch
    pub color: [f32; 4],  // linear/srgb normalized rgba
    pub params: [f32; 4], // kind (0=fill, 1=stroke, 2=line), radius, thickness, 0
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct TexInstance {
    pub dst_rect: [f32; 4], // dx, dy, dw, dh
    pub uv_rect: [f32; 4],  // u0, v0, u1, v1
    pub clip: [f32; 4],     // cx, cy, cw, ch
}

struct GpuTexture {
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

struct WindowTarget {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    textures: BTreeMap<i64, GpuTexture>,
    next_tex_id: i64,
    frame_seq: i64,
}

enum DrawBatch {
    Shapes(Range<u32>),
    Texture {
        tex_key: TextureRef,
        instance_idx: u32,
    },
}

enum TextureRef {
    User(i64),
    Transient(usize),
}

/// Shared `wgpu 31` 2D command buffer & texture compositor across guest & trusted windows.
pub struct Wgpu2dRenderer {
    instance: wgpu::Instance,
    adapter: Option<wgpu::Adapter>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    surface_format: wgpu::TextureFormat,
    globals_layout: Option<wgpu::BindGroupLayout>,
    tex_layout: Option<wgpu::BindGroupLayout>,
    sampler: Option<wgpu::Sampler>,
    shape_pipeline: Option<wgpu::RenderPipeline>,
    tex_pipeline: Option<wgpu::RenderPipeline>,
    targets: BTreeMap<i64, WindowTarget>,
}

impl Wgpu2dRenderer {
    pub fn new(instance: wgpu::Instance) -> Self {
        Self {
            instance,
            adapter: None,
            device: None,
            queue: None,
            surface_format: wgpu::TextureFormat::Bgra8UnormSrgb,
            globals_layout: None,
            tex_layout: None,
            sampler: None,
            shape_pipeline: None,
            tex_pipeline: None,
            targets: BTreeMap::new(),
        }
    }

    pub fn create_window_target(
        &mut self,
        win_id: i64,
        window: Arc<Window>,
        vsync: bool,
    ) -> Result<(), GuiError> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let surface = self
            .instance
            .create_surface(window)
            .map_err(|_| GuiError::Io)?;

        self.ensure_device_and_pipelines(&surface)?;

        let adapter = self.adapter.as_ref().ok_or(GuiError::Io)?;
        let caps = surface.get_capabilities(adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !is_srgb_format(*f))
            .or_else(|| caps.formats.first().copied())
            .unwrap_or(self.surface_format);
        if format != self.surface_format && self.targets.is_empty() {
            self.surface_format = format;
            let device = self.device.as_ref().ok_or(GuiError::Io)?;
            let globals_layout = self.globals_layout.as_ref().ok_or(GuiError::Io)?;
            let tex_layout = self.tex_layout.as_ref().ok_or(GuiError::Io)?;
            let (shape, tex) = build_pipelines(device, format, globals_layout, tex_layout);
            self.shape_pipeline = Some(shape);
            self.tex_pipeline = Some(tex);
        }
        let device = self.device.as_ref().ok_or(GuiError::Io)?;

        let present_mode = if vsync {
            wgpu::PresentMode::AutoVsync
        } else {
            wgpu::PresentMode::AutoNoVsync
        };
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);
        let color_space = wgpu::SurfaceColorSpace::Auto;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.surface_format,
            color_space,
            width,
            height,
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(device, &config);

        self.targets.insert(
            win_id,
            WindowTarget {
                surface,
                config,
                textures: BTreeMap::new(),
                next_tex_id: 1,
                frame_seq: 0,
            },
        );
        Ok(())
    }

    pub fn resize_target(&mut self, win_id: i64, width: u32, height: u32) {
        let (Some(device), Some(target)) = (self.device.as_ref(), self.targets.get_mut(&win_id))
        else {
            return;
        };
        let w = width.max(1);
        let h = height.max(1);
        if target.config.width != w || target.config.height != h {
            target.config.width = w;
            target.config.height = h;
            target.surface.configure(device, &target.config);
        }
    }

    pub fn remove_target(&mut self, win_id: i64) {
        self.targets.remove(&win_id);
    }

    pub fn upload_texture(&mut self, win_id: i64, upload: TextureUpload) -> Result<i64, GuiError> {
        let device = self.device.as_ref().ok_or(GuiError::Io)?;
        let queue = self.queue.as_ref().ok_or(GuiError::Io)?;
        let tex_layout = self.tex_layout.as_ref().ok_or(GuiError::Io)?;
        let sampler = self.sampler.as_ref().ok_or(GuiError::Io)?;
        let target = self.targets.get_mut(&win_id).ok_or(GuiError::BadHandle)?;

        let tex_id = if upload.tex_id == 0 {
            if target.textures.len() >= MAX_TEXTURES_PER_WINDOW {
                return Err(GuiError::Io);
            }
            let id = target.next_tex_id;
            target.next_tex_id += 1;
            id
        } else if target.textures.contains_key(&upload.tex_id) {
            upload.tex_id
        } else {
            return Err(GuiError::BadHandle);
        };

        let gpu_tex = create_rgba_texture(
            device,
            queue,
            tex_layout,
            sampler,
            upload.width,
            upload.height,
            &upload.rgba8,
        );
        target.textures.insert(tex_id, gpu_tex);
        Ok(tex_id)
    }

    pub fn free_texture(&mut self, win_id: i64, tex_id: i64) -> Result<(), GuiError> {
        let target = self.targets.get_mut(&win_id).ok_or(GuiError::BadHandle)?;
        target
            .textures
            .remove(&tex_id)
            .map(|_| ())
            .ok_or(GuiError::BadHandle)
    }

    pub fn submit_frame(
        &mut self,
        win_id: i64,
        cmds: &[DrawCmd],
        fonts: &mut FontCache,
    ) -> Result<i64, GuiError> {
        let device = self.device.as_ref().ok_or(GuiError::Io)?;
        let queue = self.queue.as_ref().ok_or(GuiError::Io)?;
        let globals_layout = self.globals_layout.as_ref().ok_or(GuiError::Io)?;
        let tex_layout = self.tex_layout.as_ref().ok_or(GuiError::Io)?;
        let sampler = self.sampler.as_ref().ok_or(GuiError::Io)?;
        let shape_pipeline = self.shape_pipeline.as_ref().ok_or(GuiError::Io)?;
        let tex_pipeline = self.tex_pipeline.as_ref().ok_or(GuiError::Io)?;
        let target = self.targets.get_mut(&win_id).ok_or(GuiError::BadHandle)?;

        let surf_w = target.config.width.max(1) as f32;
        let surf_h = target.config.height.max(1) as f32;
        let mut clear_color = wgpu::Color {
            r: 0.08,
            g: 0.09,
            b: 0.12,
            a: 1.0,
        };
        let mut clip_stack = vec![[0.0_f32, 0.0, surf_w, surf_h]];
        let mut shapes: Vec<ShapeInstance> = Vec::new();
        let mut tex_quads: Vec<TexInstance> = Vec::new();
        let mut transient_textures: Vec<GpuTexture> = Vec::new();
        let mut batches: Vec<DrawBatch> = Vec::new();

        for cmd in cmds {
            let clip = *clip_stack.last().unwrap_or(&[0.0, 0.0, surf_w, surf_h]);
            match cmd {
                DrawCmd::Clear { rgba } => {
                    clear_color = rgba_to_wgpu_color(*rgba);
                    shapes.clear();
                    tex_quads.clear();
                    transient_textures.clear();
                    batches.clear();
                }
                DrawCmd::PushClip { x, y, w, h } => {
                    let next = intersect_rect(clip, [*x as f32, *y as f32, *w as f32, *h as f32]);
                    clip_stack.push(next);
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
                        &mut shapes,
                        &mut batches,
                        ShapeInstance {
                            rect: [*x as f32, *y as f32, *w as f32, *h as f32],
                            clip,
                            color: rgba_to_f32(*rgba),
                            params: [0.0, *radius as f32, 0.0, 0.0],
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
                        &mut shapes,
                        &mut batches,
                        ShapeInstance {
                            rect: [*x as f32, *y as f32, *w as f32, *h as f32],
                            clip,
                            color: rgba_to_f32(*rgba),
                            params: [1.0, *radius as f32, (*thickness).max(1) as f32, 0.0],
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
                        &mut shapes,
                        &mut batches,
                        ShapeInstance {
                            rect: [*x1 as f32, *y1 as f32, *x2 as f32, *y2 as f32],
                            clip,
                            color: rgba_to_f32(*rgba),
                            params: [2.0, 0.0, (*thickness).max(1) as f32, 0.0],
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
                    let raster = fonts.rasterize_text(text, *size_px, *rgba, *style);
                    let gpu_tex = create_rgba_texture(
                        device,
                        queue,
                        tex_layout,
                        sampler,
                        raster.width,
                        raster.height,
                        &raster.rgba8,
                    );
                    let t_idx = transient_textures.len();
                    transient_textures.push(gpu_tex);
                    let q_idx = tex_quads.len() as u32;
                    tex_quads.push(TexInstance {
                        dst_rect: [
                            *x as f32,
                            *y as f32,
                            raster.width as f32,
                            raster.height as f32,
                        ],
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                        clip,
                    });
                    batches.push(DrawBatch::Texture {
                        tex_key: TextureRef::Transient(t_idx),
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
                    let Some(tex) = target.textures.get(tex_id) else {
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
                        clip,
                    });
                    batches.push(DrawBatch::Texture {
                        tex_key: TextureRef::User(*tex_id),
                        instance_idx: q_idx,
                    });
                }
            }
        }

        let frame = match target.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                target.surface.configure(device, &target.config);
                match target.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(f)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
                    _ => return Err(GuiError::Io),
                }
            }
            _ => return Err(GuiError::Io),
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let globals = GlobalsUniform {
            screen_size: [surf_w, surf_h],
            _pad: [0.0, 0.0],
        };
        let globals_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("btvm_gui_globals"),
            contents: bytemuck::bytes_of(&globals),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let globals_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("btvm_gui_globals_bg"),
            layout: globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buf.as_entire_binding(),
            }],
        });

        let shape_buf = (!shapes.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("btvm_gui_shapes"),
                contents: bytemuck::cast_slice(&shapes),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });
        let tex_buf = (!tex_quads.is_empty()).then(|| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("btvm_gui_tex_quads"),
                contents: bytemuck::cast_slice(&tex_quads),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("btvm_gui_encoder"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("btvm_gui_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            for batch in &batches {
                match batch {
                    DrawBatch::Shapes(range) => {
                        if let Some(buf) = &shape_buf {
                            pass.set_pipeline(shape_pipeline);
                            pass.set_bind_group(0, &globals_bg, &[]);
                            pass.set_vertex_buffer(0, buf.slice(..));
                            pass.draw(0..6, range.clone());
                        }
                    }
                    DrawBatch::Texture {
                        tex_key,
                        instance_idx,
                    } => {
                        if let Some(buf) = &tex_buf {
                            let bg = match tex_key {
                                TextureRef::User(id) => &target.textures[id].bind_group,
                                TextureRef::Transient(idx) => &transient_textures[*idx].bind_group,
                            };
                            pass.set_pipeline(tex_pipeline);
                            pass.set_bind_group(0, &globals_bg, &[]);
                            pass.set_bind_group(1, bg, &[]);
                            pass.set_vertex_buffer(0, buf.slice(..));
                            pass.draw(0..6, *instance_idx..(*instance_idx + 1));
                        }
                    }
                }
            }
        }
        queue.submit(std::iter::once(encoder.finish()));
        queue.present(frame);
        target.frame_seq += 1;
        Ok(target.frame_seq)
    }

    fn ensure_device_and_pipelines(
        &mut self,
        compatible_surface: &wgpu::Surface<'static>,
    ) -> Result<(), GuiError> {
        if self.device.is_some() {
            return Ok(());
        }
        let adapter =
            pollster::block_on(self.instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(compatible_surface),
                force_fallback_adapter: false,
                ..Default::default()
            }))
            .map_err(|_| GuiError::Io)?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|_| GuiError::Io)?;

        let caps = compatible_surface.get_capabilities(&adapter);
        self.surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !is_srgb_format(*f))
            .or_else(|| caps.formats.first().copied())
            .unwrap_or(wgpu::TextureFormat::Bgra8Unorm);

        self.globals_layout = Some(device.create_bind_group_layout(
            &wgpu::BindGroupLayoutDescriptor {
                label: Some("btvm_gui_globals_layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            },
        ));
        self.tex_layout = Some(
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("btvm_gui_tex_layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            }),
        );
        self.sampler = Some(device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("btvm_gui_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        }));
        let (shape, tex) = build_pipelines(
            &device,
            self.surface_format,
            self.globals_layout.as_ref().unwrap(),
            self.tex_layout.as_ref().unwrap(),
        );
        self.shape_pipeline = Some(shape);
        self.tex_pipeline = Some(tex);
        self.adapter = Some(adapter);
        self.device = Some(device);
        self.queue = Some(queue);
        Ok(())
    }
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
