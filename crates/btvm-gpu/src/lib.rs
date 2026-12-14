#![forbid(unsafe_code)]
//! `wgpu`-backed data-parallel vector accelerator exposing 100% Safe Rust APIs to `btvm`.

mod btf_ops;
mod ops;
mod resident;
mod shaders;
mod shaders_btf;
#[cfg(test)]
mod tests;

pub use btf_ops::{GpuFloat, GpuFloatFormat, GpuFloatOp};
pub use resident::{
    DEFAULT_MAX_RESIDENT_BYTES, DEFAULT_MAX_RESIDENT_SPANS, ReduceOutcome, ResidentBufferView,
    ResidentConfig, ResidentLimits, ResidentOutcome, ResidentSession, W27BinOp, W27ReduceOp,
};
pub use wgpu;

use std::sync::{Arc, Mutex, OnceLock};

use ops::ScratchBuffers;

const WORKGROUP_SIZE: u32 = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuInfo {
    pub adapter_name: String,
    pub backend: &'static str,
}

impl GpuInfo {
    pub fn new(adapter_name: impl Into<String>, backend: &'static str) -> Self {
        Self {
            adapter_name: adapter_name.into(),
            backend,
        }
    }

    pub fn from_adapter(adapter: &wgpu::Adapter) -> Self {
        let info = adapter.get_info();
        Self {
            adapter_name: info.name,
            backend: info.backend.to_str(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicOp {
    And,
    Or,
    Xor,
}

pub struct GpuEngine {
    info: GpuInfo,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) add_w27: wgpu::ComputePipeline,
    pub(crate) sub_w27: wgpu::ComputePipeline,
    pub(crate) mul_w27: wgpu::ComputePipeline,
    pub(crate) sum_w27: wgpu::ComputePipeline,
    pub(crate) tdot_w27: wgpu::ComputePipeline,
    pub(crate) dot_w27: wgpu::ComputePipeline,
    lut3: wgpu::ComputePipeline,
    packed_not: wgpu::ComputePipeline,
    packed_logic: wgpu::ComputePipeline,
    btf_binop: OnceLock<wgpu::ComputePipeline>,
    btf_fsqrt: OnceLock<wgpu::ComputePipeline>,
    scratch: Mutex<ScratchBuffers>,
}

static GLOBAL_ENGINE: OnceLock<Option<Arc<GpuEngine>>> = OnceLock::new();
static GLOBAL_PROBE: OnceLock<Option<GpuInfo>> = OnceLock::new();
static PIPELINE_COMPILE_LOCK: Mutex<()> = Mutex::new(());

fn build_pipeline(device: &wgpu::Device, label: &str, source: &str) -> wgpu::ComputePipeline {
    let _guard = PIPELINE_COMPILE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    })
}

impl GpuEngine {
    fn from_device_queue(device: wgpu::Device, queue: wgpu::Queue, info: GpuInfo) -> Self {
        let add_w27 = build_pipeline(&device, "btvm_add_w27", &shaders::add_w27_wgsl());
        let sub_w27 = build_pipeline(&device, "btvm_sub_w27", &shaders::sub_w27_wgsl());
        let mul_w27 = build_pipeline(&device, "btvm_mul_w27", &shaders::mul_w27_wgsl());
        let sum_w27 = build_pipeline(&device, "btvm_sum_w27", &shaders::sum_w27_wgsl());
        let tdot_w27 = build_pipeline(&device, "btvm_tdot_w27", &shaders::tdot_w27_wgsl());
        let dot_w27 = build_pipeline(&device, "btvm_dot_w27", &shaders::dot_w27_wgsl());
        let lut3 = build_pipeline(&device, "btvm_lut3", shaders::lut3_wgsl());
        let packed_not = build_pipeline(&device, "btvm_packed_not", shaders::packed_not_wgsl());
        let packed_logic =
            build_pipeline(&device, "btvm_packed_logic", shaders::packed_logic_wgsl());

        Self {
            info,
            device,
            queue,
            add_w27,
            sub_w27,
            mul_w27,
            sum_w27,
            tdot_w27,
            dot_w27,
            lut3,
            packed_not,
            packed_logic,
            btf_binop: OnceLock::new(),
            btf_fsqrt: OnceLock::new(),
            scratch: Mutex::new(ScratchBuffers::default()),
        }
    }

    pub(crate) fn btf_binop_pipeline(&self) -> &wgpu::ComputePipeline {
        self.btf_binop.get_or_init(|| {
            build_pipeline(
                &self.device,
                "btvm_btf_binop",
                &shaders_btf::btf_binop_wgsl(),
            )
        })
    }

    pub(crate) fn btf_fsqrt_pipeline(&self) -> &wgpu::ComputePipeline {
        self.btf_fsqrt.get_or_init(|| {
            build_pipeline(
                &self.device,
                "btvm_btf_fsqrt",
                &shaders_btf::btf_fsqrt_wgsl(),
            )
        })
    }

    /// Attaches BTVM compute pipelines directly to a host/game-engine-owned `wgpu::Device`
    /// and `wgpu::Queue` without opening a second graphics context.
    pub fn from_external(device: wgpu::Device, queue: wgpu::Queue, info: GpuInfo) -> Arc<Self> {
        Arc::new(Self::from_device_queue(device, queue, info))
    }

    /// Lazily initializes an independent GPU context for standalone CLI / non-hosted workloads.
    pub fn try_standalone() -> Option<Arc<Self>> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .ok()?;

        let info = GpuInfo::from_adapter(&adapter);
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;

        Some(Arc::new(Self::from_device_queue(device, queue, info)))
    }

    pub fn info(&self) -> &GpuInfo {
        &self.info
    }

    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Drops transient non-resident scratch and staging buffers to return VRAM to the host.
    pub fn release_scratch(&self) {
        if let Ok(mut scratch) = self.scratch.lock() {
            *scratch = ScratchBuffers::default();
        }
    }

    pub fn add_w27(&self, out: &mut [i64], a: &[i64], b: &[i64]) -> Result<(), String> {
        self.dispatch_w27_binop(&self.add_w27, out, a, b)
    }

    pub fn sub_w27(&self, out: &mut [i64], a: &[i64], b: &[i64]) -> Result<(), String> {
        self.dispatch_w27_binop(&self.sub_w27, out, a, b)
    }

    pub fn mul_w27(&self, out: &mut [i64], a: &[i64], b: &[i64]) -> Result<(), String> {
        self.dispatch_w27_binop(&self.mul_w27, out, a, b)
    }

    pub fn sum_w27(&self, lhs: &[i64]) -> Result<i128, String> {
        self.dispatch_sum_w27(lhs)
    }

    pub fn tdot_w27(&self, lhs: &[i64], weights: &[i8]) -> Result<i128, String> {
        self.dispatch_tdot_w27(lhs, weights)
    }

    pub fn dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> Result<i128, String> {
        self.dispatch_dot_w27(lhs, rhs)
    }

    pub fn lut3(&self, out: &mut [i8], b: &[i8], c: &[i8], table: &[i8; 27]) -> Result<(), String> {
        self.dispatch_lut3(out, b, c, table)
    }

    pub fn packed_not(&self, bytes: &mut [u8]) -> Result<(), String> {
        self.dispatch_packed_not(bytes)
    }

    pub fn packed_logic(&self, op: LogicOp, dst: &mut [u8], rhs: &[u8]) -> Result<(), String> {
        self.dispatch_packed_logic(op, dst, rhs)
    }
}

/// Probes adapter availability without creating a `wgpu::Device` or compiling pipelines.
pub fn probe() -> Option<&'static GpuInfo> {
    if let Some(Some(engine)) = GLOBAL_ENGINE.get() {
        return Some(engine.info());
    }
    GLOBAL_PROBE
        .get_or_init(|| {
            let instance =
                wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    ..Default::default()
                }))
                .ok()?;
            Some(GpuInfo::from_adapter(&adapter))
        })
        .as_ref()
}

pub fn is_available() -> bool {
    probe().is_some()
}

/// Returns `true` only if the standalone global `GpuEngine` has been lazily initialized.
pub fn is_global_initialized() -> bool {
    GLOBAL_ENGINE.get().is_some()
}

pub fn try_global_arc() -> Option<Arc<GpuEngine>> {
    GLOBAL_ENGINE.get_or_init(GpuEngine::try_standalone).clone()
}

pub fn try_global() -> Option<&'static GpuEngine> {
    GLOBAL_ENGINE
        .get_or_init(GpuEngine::try_standalone)
        .as_deref()
}
