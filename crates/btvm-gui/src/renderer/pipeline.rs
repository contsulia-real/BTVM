use super::{GpuTexture, ShapeInstance, TexInstance};

pub(super) fn build_pipelines(
    device: &wgpu::Device,
    surface_format: wgpu::TextureFormat,
    globals_layout: &wgpu::BindGroupLayout,
    tex_layout: &wgpu::BindGroupLayout,
) -> (wgpu::RenderPipeline, wgpu::RenderPipeline) {
    let shape_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("btvm_gui_shape_shader"),
        source: wgpu::ShaderSource::Wgsl(SHAPE_WGSL.into()),
    });
    let shape_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("btvm_gui_shape_pl"),
        bind_group_layouts: &[Some(globals_layout)],
        immediate_size: 0,
    });
    let shape_attrs = [
        wgpu::VertexAttribute {
            offset: 0,
            shader_location: 0,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 16,
            shader_location: 1,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 32,
            shader_location: 2,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 48,
            shader_location: 3,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 64,
            shader_location: 4,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 80,
            shader_location: 5,
            format: wgpu::VertexFormat::Float32x4,
        },
    ];
    let shape_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("btvm_gui_shape_pipeline"),
        layout: Some(&shape_layout),
        vertex: wgpu::VertexState {
            module: &shape_module,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<ShapeInstance>() as wgpu::BufferAddress,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &shape_attrs,
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shape_module,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: surface_format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });

    let tex_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("btvm_gui_tex_shader"),
        source: wgpu::ShaderSource::Wgsl(TEX_WGSL.into()),
    });
    let tex_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("btvm_gui_tex_pl"),
        bind_group_layouts: &[Some(globals_layout), Some(tex_layout)],
        immediate_size: 0,
    });
    let tex_attrs = [
        wgpu::VertexAttribute {
            offset: 0,
            shader_location: 0,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 16,
            shader_location: 1,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 32,
            shader_location: 2,
            format: wgpu::VertexFormat::Float32x4,
        },
        wgpu::VertexAttribute {
            offset: 48,
            shader_location: 3,
            format: wgpu::VertexFormat::Float32x4,
        },
    ];
    let tex_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("btvm_gui_tex_pipeline"),
        layout: Some(&tex_pl),
        vertex: wgpu::VertexState {
            module: &tex_module,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<TexInstance>() as wgpu::BufferAddress,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &tex_attrs,
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &tex_module,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: surface_format,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    (shape_pipeline, tex_pipeline)
}

pub(super) fn create_shared_layouts_and_sampler(
    device: &wgpu::Device,
) -> (wgpu::BindGroupLayout, wgpu::BindGroupLayout, wgpu::Sampler) {
    let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("btvm_gui_globals_layout"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });
    let tex_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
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
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("btvm_gui_sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    (globals_layout, tex_layout, sampler)
}

#[cfg(test)]
pub(crate) fn validate_pipelines_on_adapter() {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    let _dx12_visual = super::configure_instance_descriptor(&mut desc);
    let instance = wgpu::Instance::new(desc);
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    })) else {
        return;
    };
    let Ok((device, _queue)) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
    else {
        return;
    };
    let (globals_layout, tex_layout, _sampler) = create_shared_layouts_and_sampler(&device);
    let _ = build_pipelines(
        &device,
        wgpu::TextureFormat::Bgra8Unorm,
        &globals_layout,
        &tex_layout,
    );
}

pub(super) fn create_rgba_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    width: u32,
    height: u32,
    rgba8: &[u8],
) -> GpuTexture {
    let w = width.max(1);
    let h = height.max(1);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("btvm_gui_rgba_tex"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba8,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * w),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("btvm_gui_tex_bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    GpuTexture {
        _texture: texture,
        bind_group,
        width: w,
        height: h,
    }
}

pub(crate) fn pick_present_mode(
    caps: &wgpu::SurfaceCapabilities,
    vsync: bool,
) -> wgpu::PresentMode {
    if !vsync {
        return wgpu::PresentMode::AutoNoVsync;
    }
    if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
        wgpu::PresentMode::Fifo
    } else {
        wgpu::PresentMode::AutoVsync
    }
}

pub(crate) fn pick_alpha_mode(
    caps: &wgpu::SurfaceCapabilities,
    transparent: bool,
) -> wgpu::CompositeAlphaMode {
    if transparent {
        if caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            return wgpu::CompositeAlphaMode::PreMultiplied;
        }
        if caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PostMultiplied)
        {
            return wgpu::CompositeAlphaMode::PostMultiplied;
        }
    }
    if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
        wgpu::CompositeAlphaMode::Opaque
    } else {
        caps.alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto)
    }
}

pub(crate) fn rgba_is_dark(rgba: u32) -> bool {
    let r = (rgba >> 24) & 0xFF;
    let g = (rgba >> 16) & 0xFF;
    let b = (rgba >> 8) & 0xFF;
    (r * 299 + g * 587 + b * 114) / 1000 < 128
}

pub(crate) fn compute_oversized_backing_size(
    min_w: u32,
    min_h: u32,
    monitor_w: u32,
    monitor_h: u32,
    max_dim: u32,
) -> (u32, u32) {
    let cap = max_dim.max(1);
    let target_w = monitor_w.min(3840).max(min_w.max(1)).min(cap);
    let target_h = monitor_h.min(2160).max(min_h.max(1)).min(cap);
    (target_w, target_h)
}

pub(crate) fn grow_oversized_backing_size(
    req_w: u32,
    req_h: u32,
    cur_w: u32,
    cur_h: u32,
    max_dim: u32,
) -> (u32, u32) {
    let cap = max_dim.max(1);
    let grow_axis = |req: u32, cur: u32| -> u32 {
        let cur_clamped = cur.max(1).min(cap);
        let req_clamped = req.max(1).min(cap);
        if req_clamped > cur_clamped {
            req_clamped
                .saturating_add(256)
                .next_multiple_of(256)
                .min(cap)
        } else {
            cur_clamped
        }
    };
    (grow_axis(req_w, cur_w), grow_axis(req_h, cur_h))
}

pub(super) fn write_or_realloc_vertex_buf<T: bytemuck::Pod>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    slot: &mut Option<wgpu::Buffer>,
    cap: &mut usize,
    label: &str,
    data: &[T],
) {
    if data.is_empty() {
        return;
    }
    let bytes = bytemuck::cast_slice(data);
    if bytes.len() <= *cap
        && let Some(buf) = slot.as_ref()
    {
        queue.write_buffer(buf, 0, bytes);
        return;
    }
    let new_cap = bytes.len().next_power_of_two().max(256);
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: new_cap as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&buf, 0, bytes);
    *slot = Some(buf);
    *cap = new_cap;
}

pub(super) fn is_srgb_format(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Rgba8UnormSrgb
            | wgpu::TextureFormat::Bgra8UnormSrgb
            | wgpu::TextureFormat::Bc1RgbaUnormSrgb
            | wgpu::TextureFormat::Bc2RgbaUnormSrgb
            | wgpu::TextureFormat::Bc3RgbaUnormSrgb
            | wgpu::TextureFormat::Bc7RgbaUnormSrgb
            | wgpu::TextureFormat::Etc2Rgb8UnormSrgb
            | wgpu::TextureFormat::Etc2Rgb8A1UnormSrgb
            | wgpu::TextureFormat::Etc2Rgba8UnormSrgb
            | wgpu::TextureFormat::Astc {
                channel: wgpu::AstcChannel::UnormSrgb,
                ..
            }
    )
}

pub(super) fn rgba_to_f32(rgba: u32) -> [f32; 4] {
    let [r, g, b, a] = rgba.to_be_bytes();
    [
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        f32::from(a) / 255.0,
    ]
}

pub(super) fn rgba_to_wgpu_color(rgba: u32) -> wgpu::Color {
    let [r, g, b, a] = rgba_to_f32(rgba);
    wgpu::Color {
        r: f64::from(r),
        g: f64::from(g),
        b: f64::from(b),
        a: f64::from(a),
    }
}

pub(super) fn intersect_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

const SHAPE_WGSL: &str = r#"
struct Globals {
    screen_size: vec2<f32>,
    root_corner_radius: f32,
    _pad: f32,
};
@group(0) @binding(0) var<uniform> globals: Globals;

struct Inst {
    @location(0) rect: vec4<f32>,
    @location(1) clip: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) color2: vec4<f32>,
    @location(4) params: vec4<f32>, // kind, radius, thickness/blur/angle, clip_radius
    @location(5) extra: vec4<f32>,  // arc: start, sweep, cap_round, 0
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) frag_px: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) clip: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) color2: vec4<f32>,
    @location(5) params: vec4<f32>,
    @location(6) extra: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: Inst) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vid];
    let kind = inst.params.x;
    var min_p: vec2<f32>;
    var max_p: vec2<f32>;
    if kind > 1.5 && kind < 2.5 {
        let pad = inst.params.z + 2.0;
        min_p = min(inst.rect.xy, inst.rect.zw) - vec2<f32>(pad, pad);
        max_p = max(inst.rect.xy, inst.rect.zw) + vec2<f32>(pad, pad);
    } else if kind > 2.5 && kind < 3.5 {
        let pad = inst.params.z + 2.0;
        min_p = inst.rect.xy - vec2<f32>(pad, pad);
        max_p = inst.rect.xy + inst.rect.zw + vec2<f32>(pad, pad);
    } else if kind > 4.5 && kind < 5.5 {
        let pad = inst.params.z * 0.5 + 2.0;
        min_p = inst.rect.xy - vec2<f32>(pad, pad);
        max_p = inst.rect.xy + inst.rect.zw + vec2<f32>(pad, pad);
    } else {
        min_p = inst.rect.xy - vec2<f32>(1.0, 1.0);
        max_p = inst.rect.xy + inst.rect.zw + vec2<f32>(1.0, 1.0);
    }
    let px = mix(min_p, max_p, c);
    let ndc = vec2<f32>(
        (px.x / globals.screen_size.x) * 2.0 - 1.0,
        1.0 - (px.y / globals.screen_size.y) * 2.0
    );
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.frag_px = px;
    out.rect = inst.rect;
    out.clip = inst.clip;
    out.color = inst.color;
    out.color2 = inst.color2;
    out.params = inst.params;
    out.extra = inst.extra;
    return out;
}

fn sd_rounded_box(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let r = min(radius, min(half_size.x, half_size.y));
    let q = abs(p) - (half_size - vec2<f32>(r, r));
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let denom = max(dot(ba, ba), 0.0001);
    let h = clamp(dot(pa, ba) / denom, 0.0, 1.0);
    return length(pa - ba * h);
}

fn wrap_angle(a: f32) -> f32 {
    let tau = 6.28318530718;
    var r = a - floor(a / tau) * tau;
    if r < 0.0 {
        r = r + tau;
    }
    return r;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if in.frag_px.x < in.clip.x || in.frag_px.y < in.clip.y ||
       in.frag_px.x > in.clip.x + in.clip.z || in.frag_px.y > in.clip.y + in.clip.w {
        discard;
    }
    var clip_alpha = 1.0;
    if globals.root_corner_radius > 0.01 {
        let whalf = globals.screen_size * 0.5;
        let wd = sd_rounded_box(in.frag_px - whalf, whalf, globals.root_corner_radius);
        clip_alpha = clip_alpha * clamp(0.5 - wd, 0.0, 1.0);
        if clip_alpha <= 0.001 {
            discard;
        }
    }
    if in.params.w > 0.01 {
        let chalf = in.clip.zw * 0.5;
        let ccenter = in.clip.xy + chalf;
        let cd = sd_rounded_box(in.frag_px - ccenter, chalf, in.params.w);
        clip_alpha = clip_alpha * clamp(0.5 - cd, 0.0, 1.0);
        if clip_alpha <= 0.001 {
            discard;
        }
    }

    let kind = in.params.x;
    var out_color = in.color;
    var alpha = 0.0;

    if kind > 2.5 && kind < 3.5 {
        // BoxShadow
        let half_size = in.rect.zw * 0.5;
        let center = in.rect.xy + half_size;
        let d = sd_rounded_box(in.frag_px - center, half_size, in.params.y);
        let blur = max(in.params.z, 1.0);
        let t = clamp((d + blur * 0.45) / (blur * 1.45), 0.0, 1.0);
        let f = 1.0 - smoothstep(0.0, 1.0, t);
        alpha = f * f;
    } else if kind > 5.5 {
        // BackdropBlurRect (frosted acrylic surface + subtle top highlight + 1px specular rim)
        let half_size = in.rect.zw * 0.5;
        let center = in.rect.xy + half_size;
        let d = sd_rounded_box(in.frag_px - center, half_size, in.params.y);
        let fill_a = clamp(0.5 - d, 0.0, 1.0);
        let border_d = max(d, -(d + 1.0));
        let border_a = clamp(0.5 - border_d, 0.0, 1.0);
        let top_factor = clamp(1.0 - (in.frag_px.y - in.rect.y) / max(in.rect.w, 1.0), 0.0, 1.0);
        let sheen = top_factor * 0.06;
        let base_rgb = clamp(in.color.rgb + vec3<f32>(sheen, sheen, sheen), vec3<f32>(0.0), vec3<f32>(1.0));
        let rim_rgb = mix(in.color2.rgb, vec3<f32>(1.0, 1.0, 1.0), top_factor * 0.35);
        let rim_a = in.color2.a * border_a;
        let body_a = in.color.a * fill_a;
        let comb_a = clamp(body_a + rim_a * (1.0 - body_a), 0.0, 1.0);
        let comb_rgb = mix(base_rgb, rim_rgb, rim_a / max(comb_a, 0.001));
        out_color = vec4<f32>(comb_rgb, comb_a);
        alpha = 1.0;
    } else if kind > 4.5 {
        // Arc
        let r = in.params.y;
        let half_t = in.params.z * 0.5;
        let center = in.rect.xy + vec2<f32>(r, r);
        let p = in.frag_px - center;
        let ring_d = abs(length(p) - r) - half_t;
        let start = in.extra.x;
        let sweep = in.extra.y;
        let tau = 6.28318530718;
        let ang = wrap_angle(atan2(p.y, p.x) - start);
        var d = ring_d;
        if abs(sweep) < tau - 0.001 {
            let sw = abs(sweep);
            let in_ang = ang <= sw;
            if !in_ang {
                let p0 = vec2<f32>(cos(start), sin(start)) * r;
                let p1 = vec2<f32>(cos(start + sweep), sin(start + sweep)) * r;
                let end_d = min(length(p - p0), length(p - p1)) - half_t;
                if in.extra.z > 0.5 {
                    d = end_d;
                } else {
                    d = max(ring_d, end_d + half_t * 0.5);
                }
            }
        }
        alpha = clamp(0.5 - d, 0.0, 1.0);
    } else if kind > 3.5 {
        // FillLinearGradient
        let half_size = in.rect.zw * 0.5;
        let center = in.rect.xy + half_size;
        let d = sd_rounded_box(in.frag_px - center, half_size, in.params.y);
        let dir = vec2<f32>(cos(in.params.z), sin(in.params.z));
        let rel = (in.frag_px - center) / max(in.rect.zw, vec2<f32>(1.0, 1.0));
        let t = clamp(dot(rel, dir) + 0.5, 0.0, 1.0);
        out_color = mix(in.color, in.color2, t);
        alpha = clamp(0.5 - d, 0.0, 1.0);
    } else if kind > 1.5 {
        // Line
        let half_t = in.params.z * 0.5;
        let d = sd_segment(in.frag_px, in.rect.xy, in.rect.zw) - half_t;
        alpha = clamp(0.5 - d, 0.0, 1.0);
    } else {
        // FillRect / StrokeRect
        let half_size = in.rect.zw * 0.5;
        let center = in.rect.xy + half_size;
        let d = sd_rounded_box(in.frag_px - center, half_size, in.params.y);
        if kind > 0.5 {
            let t = in.params.z;
            alpha = clamp(0.5 - max(d, -(d + t)), 0.0, 1.0);
        } else {
            alpha = clamp(0.5 - d, 0.0, 1.0);
        }
    }

    let final_a = out_color.a * alpha * clip_alpha;
    if final_a <= 0.001 {
        discard;
    }
    return vec4<f32>(out_color.rgb, final_a);
}
"#;

const TEX_WGSL: &str = r#"
struct Globals {
    screen_size: vec2<f32>,
    root_corner_radius: f32,
    _pad: f32,
};
@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var tex_samp: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

struct Inst {
    @location(0) dst_rect: vec4<f32>,
    @location(1) uv_rect: vec4<f32>,
    @location(2) clip: vec4<f32>,
    @location(3) clip_params: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) frag_px: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) clip: vec4<f32>,
    @location(3) clip_params: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: Inst) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vid];
    let px = inst.dst_rect.xy + inst.dst_rect.zw * c;
    let ndc = vec2<f32>(
        (px.x / globals.screen_size.x) * 2.0 - 1.0,
        1.0 - (px.y / globals.screen_size.y) * 2.0
    );
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.frag_px = px;
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, c);
    out.clip = inst.clip;
    out.clip_params = inst.clip_params;
    return out;
}

fn sd_rounded_box_tex(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let r = min(radius, min(half_size.x, half_size.y));
    let q = abs(p) - (half_size - vec2<f32>(r, r));
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if in.frag_px.x < in.clip.x || in.frag_px.y < in.clip.y ||
       in.frag_px.x > in.clip.x + in.clip.z || in.frag_px.y > in.clip.y + in.clip.w {
        discard;
    }
    var clip_alpha = 1.0;
    if globals.root_corner_radius > 0.01 {
        let whalf = globals.screen_size * 0.5;
        let wd = sd_rounded_box_tex(in.frag_px - whalf, whalf, globals.root_corner_radius);
        clip_alpha = clip_alpha * clamp(0.5 - wd, 0.0, 1.0);
        if clip_alpha <= 0.001 {
            discard;
        }
    }
    if in.clip_params.x > 0.01 {
        let chalf = in.clip.zw * 0.5;
        let ccenter = in.clip.xy + chalf;
        let cd = sd_rounded_box_tex(in.frag_px - ccenter, chalf, in.clip_params.x);
        clip_alpha = clip_alpha * clamp(0.5 - cd, 0.0, 1.0);
        if clip_alpha <= 0.001 {
            discard;
        }
    }
    let s = textureSample(tex_samp, samp, in.uv);
    return vec4<f32>(s.rgb, s.a * clip_alpha);
}
"#;
