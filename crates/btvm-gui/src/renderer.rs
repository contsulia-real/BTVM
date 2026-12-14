use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use winit::window::Window;

use crate::font::FontCache;
use crate::{DrawCmd, GuiError, TextureUpload};

mod compile;
mod pipeline;
use compile::{DrawBatch, RenderScratch, TextureRef, compile_commands};
use pipeline::{
    build_pipelines, create_rgba_texture, create_shared_layouts_and_sampler, is_srgb_format,
    pick_alpha_mode, rgba_is_dark, write_or_realloc_vertex_buf,
};
#[cfg(not(test))]
use pipeline::{compute_oversized_backing_size, grow_oversized_backing_size, pick_present_mode};
#[cfg(test)]
pub(crate) use pipeline::{
    compute_oversized_backing_size, grow_oversized_backing_size, pick_present_mode,
    validate_pipelines_on_adapter,
};

pub(crate) fn configure_instance_descriptor(desc: &mut wgpu::InstanceDescriptor) -> bool {
    #[cfg(target_os = "windows")]
    {
        desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
        let mut opts = wgpu::BackendOptions::default();
        opts.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
        opts.dx12.latency_waitable_object = wgpu::Dx12UseFrameLatencyWaitableObject::None;
        desc.backend_options = opts.with_env();
        desc.backends.contains(wgpu::Backends::DX12)
            && desc.backend_options.dx12.presentation_system
                == wgpu::Dx12SwapchainKind::DxgiFromVisual
    }
    #[cfg(not(target_os = "windows"))]
    {
        desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::PRIMARY);
        desc.backend_options = wgpu::BackendOptions::from_env_or_default();
        false
    }
}

pub(crate) fn physical_to_viewport_logical(phys: u32, scale: f64) -> f32 {
    (f64::from(phys.max(1)) / scale.max(0.1)).max(1.0) as f32
}

pub(crate) fn physical_to_guest_logical(phys: u32, scale: f64) -> u32 {
    (f64::from(phys.max(1)) / scale.max(0.1)).ceil().max(1.0) as u32
}

const MAX_TEXTURES_PER_WINDOW: usize = 2048;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct GlobalsUniform {
    pub screen_size: [f32; 2],
    pub root_corner_radius: f32,
    pub _pad: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct ShapeInstance {
    pub rect: [f32; 4],
    pub clip: [f32; 4],
    pub color: [f32; 4],
    pub color2: [f32; 4],
    pub params: [f32; 4], // kind, radius, thickness/blur/angle, clip_radius
    pub extra: [f32; 4],  // arc: start_rad, sweep_rad, cap_round, 0
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct TexInstance {
    pub dst_rect: [f32; 4],
    pub uv_rect: [f32; 4],
    pub clip: [f32; 4],
    pub clip_params: [f32; 4],
}

pub(super) struct GpuTexture {
    pub _texture: wgpu::Texture,
    pub bind_group: wgpu::BindGroup,
    pub width: u32,
    pub height: u32,
}

struct WindowTarget {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    viewport_width: u32,
    viewport_height: u32,
    oversized_swapchain: bool,
    scale_factor: f64,
    transparent: bool,
    needs_configure: bool,
    presented_for_current_size: bool,
    dirty: bool,
    has_unpresented_submit: bool,
    last_cmds: Vec<DrawCmd>,
    globals_buf: wgpu::Buffer,
    globals_bg: wgpu::BindGroup,
    shape_buf: Option<wgpu::Buffer>,
    shape_buf_cap: usize,
    tex_buf: Option<wgpu::Buffer>,
    tex_buf_cap: usize,
    textures: HashMap<i64, GpuTexture>,
    next_tex_id: i64,
    frame_seq: i64,
    #[cfg(all(test, target_os = "windows"))]
    configure_count: usize,
}

#[derive(Clone, Hash, Eq, PartialEq)]
pub(super) struct GpuTextKey {
    pub text: String,
    pub size_px: u32,
    pub rgba: u32,
    pub style: u32,
}

/// Shared `wgpu 31` 2D command buffer & texture compositor across guest & trusted overlays.
pub struct Wgpu2dRenderer {
    instance: wgpu::Instance,
    dx12_visual: bool,
    adapter: Option<wgpu::Adapter>,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    surface_format: wgpu::TextureFormat,
    globals_layout: Option<wgpu::BindGroupLayout>,
    tex_layout: Option<wgpu::BindGroupLayout>,
    sampler: Option<wgpu::Sampler>,
    shape_pipeline: Option<wgpu::RenderPipeline>,
    tex_pipeline: Option<wgpu::RenderPipeline>,
    text_cache: HashMap<GpuTextKey, GpuTexture>,
    scratch: RenderScratch,
    targets: BTreeMap<i64, WindowTarget>,
}

impl Wgpu2dRenderer {
    pub fn new(instance: wgpu::Instance, dx12_visual: bool) -> Self {
        Self {
            instance,
            dx12_visual,
            adapter: None,
            device: None,
            queue: None,
            surface_format: wgpu::TextureFormat::Bgra8UnormSrgb,
            globals_layout: None,
            tex_layout: None,
            sampler: None,
            shape_pipeline: None,
            tex_pipeline: None,
            text_cache: HashMap::new(),
            scratch: RenderScratch::default(),
            targets: BTreeMap::new(),
        }
    }

    pub fn create_window_target(
        &mut self,
        win_id: i64,
        window: Arc<Window>,
        vsync: bool,
        transparent: bool,
    ) -> Result<(), GuiError> {
        let scale_factor = window.scale_factor().max(0.1);
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let resizable = window.is_resizable();
        let monitor_size = window
            .current_monitor()
            .or_else(|| window.primary_monitor())
            .map(|m| m.size());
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
        let oversized_swapchain =
            self.dx12_visual && adapter.get_info().backend == wgpu::Backend::Dx12 && resizable;
        let device = self.device.as_ref().ok_or(GuiError::Io)?;
        let globals_layout = self.globals_layout.as_ref().ok_or(GuiError::Io)?;
        let (swap_w, swap_h) = if oversized_swapchain {
            let (mon_w, mon_h) = monitor_size.map_or((1920, 1080), |s| (s.width, s.height));
            compute_oversized_backing_size(
                width,
                height,
                mon_w,
                mon_h,
                device.limits().max_texture_dimension_2d,
            )
        } else {
            (width, height)
        };

        let present_mode = pick_present_mode(&caps, vsync);
        let alpha_mode = pick_alpha_mode(&caps, transparent);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: swap_w,
            height: swap_h,
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(device, &config);

        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("btvm_gui_globals"),
            size: size_of::<GlobalsUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let globals_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("btvm_gui_globals_bg"),
            layout: globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buf.as_entire_binding(),
            }],
        });

        self.targets.insert(
            win_id,
            WindowTarget {
                surface,
                config,
                viewport_width: width,
                viewport_height: height,
                oversized_swapchain,
                scale_factor,
                transparent,
                needs_configure: false,
                presented_for_current_size: false,
                dirty: false,
                has_unpresented_submit: false,
                last_cmds: Vec::new(),
                globals_buf,
                globals_bg,
                shape_buf: None,
                shape_buf_cap: 0,
                tex_buf: None,
                tex_buf_cap: 0,
                textures: HashMap::new(),
                next_tex_id: 1,
                frame_seq: 0,
                #[cfg(all(test, target_os = "windows"))]
                configure_count: 1,
            },
        );
        Ok(())
    }

    pub fn resize_target(&mut self, win_id: i64, width: u32, height: u32, scale_factor: f64) {
        if width == 0 || height == 0 {
            return;
        }
        let max_dim = self
            .device
            .as_ref()
            .map_or(8192, |d| d.limits().max_texture_dimension_2d);
        let Some(target) = self.targets.get_mut(&win_id) else {
            return;
        };
        target.scale_factor = scale_factor.max(0.1);
        if target.viewport_width != width || target.viewport_height != height {
            target.viewport_width = width;
            target.viewport_height = height;
            target.presented_for_current_size = false;
            target.dirty = true;
            if target.oversized_swapchain {
                if width > target.config.width || height > target.config.height {
                    let (new_w, new_h) = grow_oversized_backing_size(
                        width,
                        height,
                        target.config.width,
                        target.config.height,
                        max_dim,
                    );
                    if new_w != target.config.width || new_h != target.config.height {
                        target.config.width = new_w;
                        target.config.height = new_h;
                        target.needs_configure = true;
                    }
                }
            } else {
                target.config.width = width;
                target.config.height = height;
                target.needs_configure = true;
            }
        }
    }

    #[cfg(all(test, target_os = "windows"))]
    pub(crate) fn target_configure_count(&self, win_id: i64) -> Option<usize> {
        self.targets.get(&win_id).map(|t| t.configure_count)
    }

    pub fn needs_present(&self, win_id: i64) -> bool {
        self.targets
            .get(&win_id)
            .is_some_and(|t| t.dirty || !t.presented_for_current_size)
    }

    pub fn has_unpresented_submit(&self, win_id: i64) -> bool {
        self.targets
            .get(&win_id)
            .is_some_and(|t| t.has_unpresented_submit)
    }

    pub fn mark_dirty(&mut self, win_id: i64) {
        if let Some(target) = self.targets.get_mut(&win_id) {
            target.dirty = true;
        }
    }

    pub fn target_logical_size(&self, win_id: i64) -> Option<(i64, i64)> {
        let target = self.targets.get(&win_id)?;
        let lw = i64::from(physical_to_guest_logical(
            target.viewport_width,
            target.scale_factor,
        ));
        let lh = i64::from(physical_to_guest_logical(
            target.viewport_height,
            target.scale_factor,
        ));
        Some((lw, lh))
    }

    pub fn target_is_dark(&self, win_id: i64) -> Option<bool> {
        let target = self.targets.get(&win_id)?;
        for cmd in &target.last_cmds {
            match cmd {
                DrawCmd::Clear { rgba } => return Some(rgba_is_dark(*rgba)),
                DrawCmd::FillRect {
                    x: 0,
                    y: 0,
                    w,
                    h,
                    rgba,
                    ..
                } if *w > 0 && *h > 0 && (*rgba & 0xFF) >= 0x80 => {
                    return Some(rgba_is_dark(*rgba));
                }
                _ => {}
            }
        }
        None
    }

    pub fn stage_frame(&mut self, win_id: i64, cmds: Vec<DrawCmd>) -> Result<i64, GuiError> {
        let target = self.targets.get_mut(&win_id).ok_or(GuiError::BadHandle)?;
        for cmd in &cmds {
            if let DrawCmd::BlitTexture { tex_id, .. } = cmd
                && !target.textures.contains_key(tex_id)
            {
                return Err(GuiError::BadHandle);
            }
        }
        target.last_cmds = cmds;
        target.frame_seq += 1;
        target.dirty = true;
        target.has_unpresented_submit = true;
        Ok(target.frame_seq)
    }

    #[allow(dead_code)]
    pub fn present_frame(&mut self, win_id: i64, fonts: &Mutex<FontCache>) -> Result<(), GuiError> {
        self.present_frame_with_overlay(win_id, None, fonts)
    }

    pub fn present_frame_with_overlay(
        &mut self,
        win_id: i64,
        overlay_cmds: Option<&[DrawCmd]>,
        fonts: &Mutex<FontCache>,
    ) -> Result<(), GuiError> {
        let cmds = {
            let target = self.targets.get_mut(&win_id).ok_or(GuiError::BadHandle)?;
            let has_overlay = overlay_cmds.is_some_and(|c| !c.is_empty());
            if (target.last_cmds.is_empty() && !has_overlay)
                || target.viewport_width == 0
                || target.viewport_height == 0
            {
                target.dirty = false;
                return Ok(());
            }
            std::mem::take(&mut target.last_cmds)
        };
        let res = self.render_target(win_id, &cmds, overlay_cmds, fonts);
        if let Some(target) = self.targets.get_mut(&win_id) {
            target.last_cmds = cmds;
        }
        res
    }

    pub fn remove_target(&mut self, win_id: i64) {
        self.targets.remove(&win_id);
    }

    pub fn rename_target(&mut self, old_id: i64, new_id: i64) -> bool {
        let Some(mut target) = self.targets.remove(&old_id) else {
            return false;
        };
        target.last_cmds.clear();
        target.dirty = true;
        target.has_unpresented_submit = false;
        target.frame_seq = 0;
        self.targets.insert(new_id, target);
        true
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

    #[allow(dead_code)]
    pub fn submit_frame(
        &mut self,
        win_id: i64,
        cmds: &[DrawCmd],
        fonts: &Mutex<FontCache>,
    ) -> Result<i64, GuiError> {
        let seq = self.stage_frame(win_id, cmds.to_vec())?;
        self.present_frame(win_id, fonts)?;
        Ok(seq)
    }

    fn render_target(
        &mut self,
        win_id: i64,
        cmds: &[DrawCmd],
        overlay_cmds: Option<&[DrawCmd]>,
        fonts: &Mutex<FontCache>,
    ) -> Result<(), GuiError> {
        let device = self.device.as_ref().ok_or(GuiError::Io)?;
        let queue = self.queue.as_ref().ok_or(GuiError::Io)?;
        let tex_layout = self.tex_layout.as_ref().ok_or(GuiError::Io)?;
        let sampler = self.sampler.as_ref().ok_or(GuiError::Io)?;
        let shape_pipeline = self.shape_pipeline.as_ref().ok_or(GuiError::Io)?;
        let tex_pipeline = self.tex_pipeline.as_ref().ok_or(GuiError::Io)?;
        let target = self.targets.get_mut(&win_id).ok_or(GuiError::BadHandle)?;

        let scale_f64 = target.scale_factor.max(0.1);
        let scale = scale_f64 as f32;
        let vp_w = target.viewport_width.min(target.config.width).max(1);
        let vp_h = target.viewport_height.min(target.config.height).max(1);
        let surf_w = physical_to_viewport_logical(vp_w, scale_f64);
        let surf_h = physical_to_viewport_logical(vp_h, scale_f64);
        let mut clear_color = if target.transparent {
            wgpu::Color::TRANSPARENT
        } else {
            wgpu::Color {
                r: 0.11,
                g: 0.06,
                b: 0.08,
                a: 1.0,
            }
        };

        self.scratch.shapes.clear();
        self.scratch.tex_quads.clear();
        self.scratch.text_keys.clear();
        self.scratch.batches.clear();
        self.scratch.root_corner_radius = 0.0;

        {
            let mut fonts_guard = fonts.lock().unwrap();
            compile_commands(
                cmds,
                surf_w,
                surf_h,
                scale,
                &mut clear_color,
                true,
                true,
                &target.textures,
                &mut self.text_cache,
                &mut self.scratch,
                &mut fonts_guard,
                device,
                queue,
                tex_layout,
                sampler,
            )?;

            if let Some(overlay) = overlay_cmds
                && !overlay.is_empty()
            {
                compile_commands(
                    overlay,
                    surf_w,
                    surf_h,
                    scale,
                    &mut clear_color,
                    true,
                    false,
                    &target.textures,
                    &mut self.text_cache,
                    &mut self.scratch,
                    &mut fonts_guard,
                    device,
                    queue,
                    tex_layout,
                    sampler,
                )?;
            }
        }

        if target.needs_configure {
            target.surface.configure(device, &target.config);
            #[cfg(all(test, target_os = "windows"))]
            {
                target.configure_count += 1;
            }
            target.needs_configure = false;
        }

        let frame = match target.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                target.surface.configure(device, &target.config);
                #[cfg(all(test, target_os = "windows"))]
                {
                    target.configure_count += 1;
                }
                match target.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(f)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
                    _ => return Err(GuiError::Io),
                }
            }
            _ => return Err(GuiError::Io),
        };
        let attach_w = vp_w.min(frame.texture.width()).max(1);
        let attach_h = vp_h.min(frame.texture.height()).max(1);
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let effective_root_radius = if target.config.alpha_mode == wgpu::CompositeAlphaMode::Opaque
        {
            0.0
        } else {
            self.scratch.root_corner_radius
        };
        let globals = GlobalsUniform {
            screen_size: [surf_w, surf_h],
            root_corner_radius: effective_root_radius,
            _pad: 0.0,
        };
        queue.write_buffer(&target.globals_buf, 0, bytemuck::bytes_of(&globals));
        write_or_realloc_vertex_buf(
            device,
            queue,
            &mut target.shape_buf,
            &mut target.shape_buf_cap,
            "btvm_gui_shapes",
            &self.scratch.shapes,
        );
        write_or_realloc_vertex_buf(
            device,
            queue,
            &mut target.tex_buf,
            &mut target.tex_buf_cap,
            "btvm_gui_tex_quads",
            &self.scratch.tex_quads,
        );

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
            pass.set_viewport(0.0, 0.0, attach_w as f32, attach_h as f32, 0.0, 1.0);
            pass.set_scissor_rect(0, 0, attach_w, attach_h);
            for batch in self.scratch.batches.iter() {
                match batch {
                    DrawBatch::Shapes(range) => {
                        if let Some(buf) = &target.shape_buf {
                            pass.set_pipeline(shape_pipeline);
                            pass.set_bind_group(0, &target.globals_bg, &[]);
                            pass.set_vertex_buffer(0, buf.slice(..));
                            pass.draw(0..6, range.clone());
                        }
                    }
                    DrawBatch::Texture {
                        tex_key,
                        instance_idx,
                    } => {
                        if let Some(buf) = &target.tex_buf {
                            let bg = match tex_key {
                                TextureRef::User(id) => &target.textures[id].bind_group,
                                TextureRef::Cached(idx) => {
                                    &self.text_cache[&self.scratch.text_keys[*idx]].bind_group
                                }
                            };
                            pass.set_pipeline(tex_pipeline);
                            pass.set_bind_group(0, &target.globals_bg, &[]);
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
        let _ = device.poll(wgpu::PollType::Poll);
        target.presented_for_current_size = true;
        target.dirty = false;
        target.has_unpresented_submit = false;
        Ok(())
    }

    fn ensure_device_and_pipelines(
        &mut self,
        compatible_surface: &wgpu::Surface<'static>,
    ) -> Result<(), GuiError> {
        if self.device.is_some() {
            return Ok(());
        }
        let preferred_power =
            wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
        let adapter =
            pollster::block_on(self.instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: preferred_power,
                compatible_surface: Some(compatible_surface),
                force_fallback_adapter: false,
                ..Default::default()
            }))
            .or_else(|_| {
                pollster::block_on(self.instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::None,
                    compatible_surface: Some(compatible_surface),
                    force_fallback_adapter: false,
                    ..Default::default()
                }))
            })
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

        let (globals_layout, tex_layout, sampler) = create_shared_layouts_and_sampler(&device);
        let (shape, tex) =
            build_pipelines(&device, self.surface_format, &globals_layout, &tex_layout);
        self.globals_layout = Some(globals_layout);
        self.tex_layout = Some(tex_layout);
        self.sampler = Some(sampler);
        self.shape_pipeline = Some(shape);
        self.tex_pipeline = Some(tex);
        self.adapter = Some(adapter);
        self.device = Some(device);
        self.queue = Some(queue);
        Ok(())
    }
}
