//! Lock-free cooperative GPU frame budget and telemetry counters (pure-Safe, zero-dependency).

use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

/// Default VRAM budget for cross-instruction GPU-resident vector spans (128 MiB).
pub const DEFAULT_GPU_VRAM_BUDGET_BYTES: u64 = 128 << 20;

/// Default maximum number of distinct spans kept resident in GPU VRAM.
pub const DEFAULT_GPU_MAX_RESIDENT_SPANS: usize = 32;

/// Host-controlled GPU load shedding policy shared between renderer and VM instances.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GpuLoadMode {
    /// Normal threshold-based GPU offloading and cross-instruction residency.
    #[default]
    Normal = 0,
    /// Only run ops that hit already-resident VRAM spans; shed new uploads and
    /// non-resident dispatches back to CPU SIMD/threads to avoid starving render passes.
    YieldToRender = 1,
    /// Shed all GPU dispatches back to CPU SIMD/threads (existing dirty VRAM spans
    /// are flushed cleanly on demand without launching new GPU work).
    CpuOnly = 2,
}

impl GpuLoadMode {
    #[inline]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::YieldToRender,
            2 => Self::CpuOnly,
            _ => Self::Normal,
        }
    }
}

/// Snapshot of per-frame or cumulative GPU compute and VRAM residency telemetry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GpuStatsSnapshot {
    pub dispatches: u64,
    pub resident_hits: u64,
    pub uploads: u64,
    pub readback_stalls: u64,
    pub cpu_fallbacks_budget: u64,
    pub resident_bytes: u64,
}

/// Shared, lock-free budget and load-shedding controller for one or more BTVM `Vm` instances.
///
/// Game engines and renderers can mutate `load_mode`, `threshold_scale`, and VRAM limits at
/// any frame boundary without taking locks or pausing VM execution.
#[derive(Debug)]
pub struct GpuBudget {
    load_mode: AtomicU8,
    threshold_scale: AtomicUsize,
    max_resident_bytes: AtomicU64,
    max_resident_spans: AtomicUsize,
    dispatches: AtomicU64,
    resident_hits: AtomicU64,
    uploads: AtomicU64,
    readback_stalls: AtomicU64,
    cpu_fallbacks_budget: AtomicU64,
    resident_bytes: AtomicU64,
}

impl Default for GpuBudget {
    fn default() -> Self {
        Self::new(
            DEFAULT_GPU_VRAM_BUDGET_BYTES,
            DEFAULT_GPU_MAX_RESIDENT_SPANS,
        )
    }
}

impl GpuBudget {
    /// Creates a new budget controller with the given initial VRAM byte and span limits.
    pub fn new(max_resident_bytes: u64, max_resident_spans: usize) -> Self {
        Self {
            load_mode: AtomicU8::new(GpuLoadMode::Normal as u8),
            threshold_scale: AtomicUsize::new(1),
            max_resident_bytes: AtomicU64::new(max_resident_bytes),
            max_resident_spans: AtomicUsize::new(max_resident_spans),
            dispatches: AtomicU64::new(0),
            resident_hits: AtomicU64::new(0),
            uploads: AtomicU64::new(0),
            readback_stalls: AtomicU64::new(0),
            cpu_fallbacks_budget: AtomicU64::new(0),
            resident_bytes: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn load_mode(&self) -> GpuLoadMode {
        GpuLoadMode::from_u8(self.load_mode.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn set_load_mode(&self, mode: GpuLoadMode) {
        self.load_mode.store(mode as u8, Ordering::Relaxed);
    }

    #[inline]
    pub fn threshold_scale(&self) -> usize {
        self.threshold_scale.load(Ordering::Relaxed).max(1)
    }

    /// Scales `gpu_min_elements` thresholds dynamically (`>= 1`). Higher values push medium
    /// vectors back to CPU SIMD/threads when GPU render load rises.
    #[inline]
    pub fn set_threshold_scale(&self, scale: usize) {
        self.threshold_scale.store(scale.max(1), Ordering::Relaxed);
    }

    #[inline]
    pub fn max_resident_bytes(&self) -> u64 {
        self.max_resident_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_max_resident_bytes(&self, bytes: u64) {
        self.max_resident_bytes.store(bytes, Ordering::Relaxed);
    }

    #[inline]
    pub fn max_resident_spans(&self) -> usize {
        self.max_resident_spans.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_max_resident_spans(&self, spans: usize) {
        self.max_resident_spans.store(spans, Ordering::Relaxed);
    }

    /// Reads cumulative telemetry counters and current resident VRAM usage.
    pub fn stats(&self) -> GpuStatsSnapshot {
        GpuStatsSnapshot {
            dispatches: self.dispatches.load(Ordering::Relaxed),
            resident_hits: self.resident_hits.load(Ordering::Relaxed),
            uploads: self.uploads.load(Ordering::Relaxed),
            readback_stalls: self.readback_stalls.load(Ordering::Relaxed),
            cpu_fallbacks_budget: self.cpu_fallbacks_budget.load(Ordering::Relaxed),
            resident_bytes: self.resident_bytes.load(Ordering::Relaxed),
        }
    }

    /// Atomically resets cumulative event counters for per-frame tracking and returns them
    /// together with the current `resident_bytes` gauge.
    pub fn take_frame_stats(&self) -> GpuStatsSnapshot {
        GpuStatsSnapshot {
            dispatches: self.dispatches.swap(0, Ordering::Relaxed),
            resident_hits: self.resident_hits.swap(0, Ordering::Relaxed),
            uploads: self.uploads.swap(0, Ordering::Relaxed),
            readback_stalls: self.readback_stalls.swap(0, Ordering::Relaxed),
            cpu_fallbacks_budget: self.cpu_fallbacks_budget.swap(0, Ordering::Relaxed),
            resident_bytes: self.resident_bytes.load(Ordering::Relaxed),
        }
    }

    #[cfg(feature = "gpu")]
    #[inline]
    pub(crate) fn record_dispatch(&self, count: u64) {
        if count > 0 {
            self.dispatches.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "gpu")]
    #[inline]
    pub(crate) fn record_resident_hit(&self, count: u64) {
        if count > 0 {
            self.resident_hits.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "gpu")]
    #[inline]
    pub(crate) fn record_upload(&self, count: u64) {
        if count > 0 {
            self.uploads.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "gpu")]
    #[inline]
    pub(crate) fn record_readback_stall(&self, count: u64) {
        if count > 0 {
            self.readback_stalls.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "gpu")]
    #[inline]
    pub(crate) fn record_cpu_fallback_budget(&self, count: u64) {
        if count > 0 {
            self.cpu_fallbacks_budget
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    #[cfg(feature = "gpu")]
    #[inline]
    pub(crate) fn set_resident_bytes(&self, bytes: u64) {
        self.resident_bytes.store(bytes, Ordering::Relaxed);
    }
}
