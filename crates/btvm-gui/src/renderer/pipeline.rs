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
    _pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> globals: Globals;

struct Inst {
    @location(0) rect: vec4<f32>,
    @location(1) clip: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) params: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) frag_px: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) clip: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) params: vec4<f32>,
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
    var min_p: vec2<f32>;
    var max_p: vec2<f32>;
    if inst.params.x > 1.5 {
        let pad = inst.params.z + 2.0;
        min_p = min(inst.rect.xy, inst.rect.zw) - vec2<f32>(pad, pad);
        max_p = max(inst.rect.xy, inst.rect.zw) + vec2<f32>(pad, pad);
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
    out.params = inst.params;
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

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if in.frag_px.x < in.clip.x || in.frag_px.y < in.clip.y ||
       in.frag_px.x > in.clip.x + in.clip.z || in.frag_px.y > in.clip.y + in.clip.w {
        discard;
    }
    var dist: f32;
    if in.params.x > 1.5 {
        let half_t = in.params.z * 0.5;
        dist = sd_segment(in.frag_px, in.rect.xy, in.rect.zw) - half_t;
    } else {
        let half_size = in.rect.zw * 0.5;
        let center = in.rect.xy + half_size;
        let d = sd_rounded_box(in.frag_px - center, half_size, in.params.y);
        if in.params.x > 0.5 {
            let t = in.params.z;
            dist = max(d, -(d + t));
        } else {
            dist = d;
        }
    }
    let alpha = clamp(0.5 - dist, 0.0, 1.0);
    if alpha <= 0.001 {
        discard;
    }
    return vec4<f32>(in.color.rgb, in.color.a * alpha);
}
"#;

const TEX_WGSL: &str = r#"
struct Globals {
    screen_size: vec2<f32>,
    _pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var tex_samp: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

struct Inst {
    @location(0) dst_rect: vec4<f32>,
    @location(1) uv_rect: vec4<f32>,
    @location(2) clip: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) frag_px: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) clip: vec4<f32>,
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
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if in.frag_px.x < in.clip.x || in.frag_px.y < in.clip.y ||
       in.frag_px.x > in.clip.x + in.clip.z || in.frag_px.y > in.clip.y + in.clip.w {
        discard;
    }
    return textureSample(tex_samp, samp, in.uv);
}
"#;
