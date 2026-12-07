//! Cross-instruction GPU VRAM resident buffer pool coherent with `BankResidency`.

mod batch;
mod interop;
mod reduce;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use wgpu::BufferUsages;

use crate::GpuEngine;
use crate::ops::{GPU_MAX_INT_ELEMS, SlotBuf, ensure_slot, readback_bytes};
use batch::PendingBatch;

pub const DEFAULT_MAX_RESIDENT_SPANS: usize = 32;
pub const DEFAULT_MAX_RESIDENT_BYTES: u64 = 128 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResidentConfig {
    pub max_spans: usize,
    pub max_bytes: u64,
    pub extra_usages: BufferUsages,
}

impl Default for ResidentConfig {
    fn default() -> Self {
        Self {
            max_spans: DEFAULT_MAX_RESIDENT_SPANS,
            max_bytes: DEFAULT_MAX_RESIDENT_BYTES,
            extra_usages: BufferUsages::empty(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResidentLimits {
    pub max_spans: usize,
    pub max_bytes: u64,
}

impl Default for ResidentLimits {
    fn default() -> Self {
        Self {
            max_spans: DEFAULT_MAX_RESIDENT_SPANS,
            max_bytes: DEFAULT_MAX_RESIDENT_BYTES,
        }
    }
}

/// Borrowed GPU-resident buffer handle for zero-copy renderer/compute interop.
#[derive(Clone, Debug)]
pub struct ResidentBufferView {
    pub buffer: wgpu::Buffer,
    pub byte_len: u64,
    pub count: usize,
    pub dirty: bool,
    pub submission: Option<wgpu::SubmissionIndex>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum W27BinOp {
    Add,
    Sub,
    Mul,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum W27ReduceOp {
    Sum,
    Dot,
    Tdot,
}

#[derive(Debug, Default)]
pub struct ResidentOutcome {
    pub uploaded: Vec<(i64, i64)>,
    pub flushed: Vec<(i64, i64)>,
    pub dst_dirty: (i64, i64),
    pub resident_hit: bool,
    pub resident_bytes: u64,
}

#[derive(Debug, Default)]
pub struct ReduceOutcome {
    pub total: i128,
    pub uploaded: Vec<(i64, i64)>,
    pub flushed: Vec<(i64, i64)>,
    pub resident_hit: bool,
    pub resident_bytes: u64,
}

struct ResidentSpan {
    key: (i64, usize),
    buf: wgpu::Buffer,
    bytes: u64,
    dirty: bool,
    exported: bool,
    last_use: u64,
}

#[derive(Default)]
struct ResidentState {
    spans: Vec<ResidentSpan>,
    free_pool: Vec<(u64, wgpu::Buffer)>,
    pending: PendingBatch,
    total_bytes: u64,
    clock: u64,
    w_buf: Option<SlotBuf>,
    out_reduce: Option<SlotBuf>,
    staging: Option<SlotBuf>,
    cpu_scratch: Vec<i64>,
    w_pack: Vec<u8>,
    read_bytes: Vec<u8>,
}

/// Manages GPU-resident `W27` vector spans across consecutive BTVM vector instructions.
pub struct ResidentSession {
    engine: Arc<GpuEngine>,
    extra_usages: BufferUsages,
    max_spans: AtomicUsize,
    max_bytes: AtomicU64,
    resident_bytes: AtomicU64,
    has_dirty: AtomicBool,
    has_any: AtomicBool,
    state: Mutex<ResidentState>,
}

#[inline]
fn spans_overlap(a_start: i64, a_len: i64, b_start: i64, b_len: i64) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
}

impl ResidentSession {
    pub fn new(engine: Arc<GpuEngine>) -> Self {
        Self::with_config(engine, ResidentConfig::default())
    }

    pub fn with_config(engine: Arc<GpuEngine>, config: ResidentConfig) -> Self {
        Self {
            engine,
            extra_usages: config.extra_usages,
            max_spans: AtomicUsize::new(config.max_spans),
            max_bytes: AtomicU64::new(config.max_bytes),
            resident_bytes: AtomicU64::new(0),
            has_dirty: AtomicBool::new(false),
            has_any: AtomicBool::new(false),
            state: Mutex::new(ResidentState::default()),
        }
    }

    pub fn engine(&self) -> &Arc<GpuEngine> {
        &self.engine
    }

    #[inline]
    pub fn resident_bytes(&self) -> u64 {
        self.resident_bytes.load(Ordering::Acquire)
    }

    #[inline]
    pub fn limits(&self) -> ResidentLimits {
        ResidentLimits {
            max_spans: self.max_spans.load(Ordering::Relaxed),
            max_bytes: self.max_bytes.load(Ordering::Relaxed),
        }
    }

    #[inline]
    pub fn set_limits(&self, limits: ResidentLimits) {
        self.max_spans.store(limits.max_spans, Ordering::Relaxed);
        self.max_bytes.store(limits.max_bytes, Ordering::Relaxed);
    }

    #[inline]
    pub fn has_dirty(&self) -> bool {
        self.has_dirty.load(Ordering::Acquire)
    }

    #[inline]
    pub fn has_any(&self) -> bool {
        self.has_any.load(Ordering::Acquire)
    }

    pub fn is_span_resident(&self, start: i64, count: usize) -> bool {
        if !self.has_any() {
            return false;
        }
        self.state
            .lock()
            .is_ok_and(|s| s.spans.iter().any(|sp| sp.key == (start, count)))
    }

    fn sync_flags(&self, state: &ResidentState) {
        self.has_any
            .store(!state.spans.is_empty(), Ordering::Release);
        self.has_dirty
            .store(state.spans.iter().any(|s| s.dirty), Ordering::Release);
        self.resident_bytes
            .store(state.total_bytes, Ordering::Release);
    }

    fn take_storage_buf(&self, state: &mut ResidentState, bytes: u64) -> wgpu::Buffer {
        if let Some(pos) = state
            .free_pool
            .iter()
            .position(|(cap, _)| *cap >= bytes && *cap <= bytes.saturating_mul(2).max(4096))
        {
            return state.free_pool.swap_remove(pos).1;
        }
        self.engine.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("btvm_res_span"),
            size: bytes,
            usage: BufferUsages::STORAGE
                | BufferUsages::COPY_DST
                | BufferUsages::COPY_SRC
                | self.extra_usages,
            mapped_at_creation: false,
        })
    }

    fn recycle_buf(state: &mut ResidentState, bytes: u64, buf: wgpu::Buffer) {
        state
            .pending
            .defer_recycle(bytes, buf, &mut state.free_pool);
    }

    fn retire_span_buf(state: &mut ResidentState, span: ResidentSpan) {
        if !span.exported {
            Self::recycle_buf(state, span.bytes, span.buf);
        }
    }

    fn download_span(
        &self,
        state: &mut ResidentState,
        idx: usize,
        write_cpu: &mut impl FnMut(i64, &[i64]),
        flushed: &mut Vec<(i64, i64)>,
    ) -> Result<(), String> {
        let (start, count) = state.spans[idx].key;
        let bytes = state.spans[idx].bytes;
        ensure_slot(
            &self.engine.device,
            &mut state.staging,
            bytes,
            BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            "btvm_res_staging",
        );
        let ResidentState {
            spans,
            staging,
            pending,
            free_pool,
            cpu_scratch,
            ..
        } = state;
        let staging_ref = &staging.as_ref().unwrap().buf;
        let sub = pending.copy_and_submit(
            &self.engine.device,
            &self.engine.queue,
            &spans[idx].buf,
            staging_ref,
            bytes,
            free_pool,
        );
        cpu_scratch.resize(count, 0);
        readback_bytes(
            &self.engine.device,
            staging_ref,
            bytes,
            bytemuck::cast_slice_mut(&mut cpu_scratch[..count]),
            sub,
        )?;
        write_cpu(start, &cpu_scratch[..count]);
        spans[idx].dirty = false;
        flushed.push((start, (count * 27) as i64));
        Ok(())
    }

    fn evict_overlapping(
        &self,
        state: &mut ResidentState,
        target_key: (i64, usize),
        exact_keep: bool,
        write_cpu: &mut impl FnMut(i64, &[i64]),
        flushed: &mut Vec<(i64, i64)>,
    ) -> Result<(), String> {
        let t_trits = (target_key.1 * 27) as i64;
        let mut i = 0;
        while i < state.spans.len() {
            let key = state.spans[i].key;
            let keep = exact_keep && key == target_key;
            let overlaps = spans_overlap(key.0, (key.1 * 27) as i64, target_key.0, t_trits);
            if !keep && overlaps {
                if state.spans[i].dirty {
                    self.download_span(state, i, write_cpu, flushed)?;
                }
                let removed = state.spans.swap_remove(i);
                state.total_bytes -= removed.bytes;
                Self::retire_span_buf(state, removed);
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    fn enforce_quota(
        &self,
        state: &mut ResidentState,
        extra_bytes: u64,
        protected: &[(i64, usize)],
        write_cpu: &mut impl FnMut(i64, &[i64]),
        flushed: &mut Vec<(i64, i64)>,
    ) -> Result<(), String> {
        let max_spans = self.max_spans.load(Ordering::Relaxed);
        let max_bytes = self.max_bytes.load(Ordering::Relaxed);
        while state.spans.len() >= max_spans || state.total_bytes + extra_bytes > max_bytes {
            let clean_victim = state
                .spans
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.dirty && !protected.contains(&s.key))
                .min_by_key(|(_, s)| s.last_use)
                .map(|(i, _)| i);
            let victim = clean_victim.or_else(|| {
                state
                    .spans
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !protected.contains(&s.key))
                    .min_by_key(|(_, s)| s.last_use)
                    .map(|(i, _)| i)
            });
            let Some(idx) = victim else {
                break;
            };
            if state.spans[idx].dirty {
                self.download_span(state, idx, write_cpu, flushed)?;
            }
            let removed = state.spans.swap_remove(idx);
            state.total_bytes -= removed.bytes;
            Self::retire_span_buf(state, removed);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_input(
        &self,
        state: &mut ResidentState,
        key: (i64, usize),
        is_host_dirty: &impl Fn(i64, i64) -> bool,
        read_cpu: &mut impl FnMut(i64, &mut [i64]),
        write_cpu: &mut impl FnMut(i64, &[i64]),
        uploaded: &mut Vec<(i64, i64)>,
        flushed: &mut Vec<(i64, i64)>,
        protected: &[(i64, usize)],
    ) -> Result<usize, String> {
        let len_trits = (key.1 * 27) as i64;
        self.evict_overlapping(state, key, true, write_cpu, flushed)?;
        state.clock += 1;
        let tick = state.clock;
        if let Some(pos) = state.spans.iter().position(|s| s.key == key) {
            if state.spans[pos].dirty || !is_host_dirty(key.0, len_trits) {
                state.spans[pos].last_use = tick;
                return Ok(pos);
            }
            let bytes = state.spans[pos].bytes;
            if state.pending.has_pending() {
                let ResidentState {
                    pending, free_pool, ..
                } = &mut *state;
                pending.submit(&self.engine.queue, free_pool);
            }
            if state.spans[pos].exported {
                state.spans[pos].buf = self.take_storage_buf(state, bytes);
                state.spans[pos].exported = false;
            }
            state.cpu_scratch.resize(key.1, 0);
            read_cpu(key.0, &mut state.cpu_scratch[..key.1]);
            self.engine.queue.write_buffer(
                &state.spans[pos].buf,
                0,
                bytemuck::cast_slice(&state.cpu_scratch[..key.1]),
            );
            state.spans[pos].last_use = tick;
            debug_assert_eq!(bytes, (key.1 * size_of::<i64>()) as u64);
            uploaded.push((key.0, len_trits));
            return Ok(pos);
        }

        let bytes = (key.1 * size_of::<i64>()) as u64;
        self.enforce_quota(state, bytes, protected, write_cpu, flushed)?;
        let buf = self.take_storage_buf(state, bytes);
        state.cpu_scratch.resize(key.1, 0);
        read_cpu(key.0, &mut state.cpu_scratch[..key.1]);
        self.engine
            .queue
            .write_buffer(&buf, 0, bytemuck::cast_slice(&state.cpu_scratch[..key.1]));
        state.total_bytes += bytes;
        state.spans.push(ResidentSpan {
            key,
            buf,
            bytes,
            dirty: false,
            exported: false,
            last_use: tick,
        });
        uploaded.push((key.0, len_trits));
        Ok(state.spans.len() - 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn exec_w27_binop(
        &self,
        op: W27BinOp,
        dst: i64,
        a: i64,
        b: i64,
        count: usize,
        is_host_dirty: impl Fn(i64, i64) -> bool,
        mut read_cpu: impl FnMut(i64, &mut [i64]),
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<ResidentOutcome, String> {
        if count == 0 || count > GPU_MAX_INT_ELEMS {
            return Err("count out of single-dispatch resident bounds".into());
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let mut outcome = ResidentOutcome {
            dst_dirty: (dst, (count * 27) as i64),
            ..ResidentOutcome::default()
        };
        let a_key = (a, count);
        let b_key = (b, count);
        let d_key = (dst, count);
        let protected = [a_key, b_key, d_key];
        let had_hit = state
            .spans
            .iter()
            .any(|s| s.key == a_key || s.key == b_key || s.key == d_key);
        outcome.resident_hit = had_hit;

        let res = (|| -> Result<(), String> {
            self.ensure_input(
                &mut state,
                a_key,
                &is_host_dirty,
                &mut read_cpu,
                &mut write_cpu,
                &mut outcome.uploaded,
                &mut outcome.flushed,
                &protected,
            )?;
            let idx_b = if b_key == a_key {
                state.spans.iter().position(|s| s.key == a_key).unwrap()
            } else {
                self.ensure_input(
                    &mut state,
                    b_key,
                    &is_host_dirty,
                    &mut read_cpu,
                    &mut write_cpu,
                    &mut outcome.uploaded,
                    &mut outcome.flushed,
                    &protected,
                )?
            };
            // Evict any spans partially overlapping `dst` (not exact same key).
            self.evict_overlapping(
                &mut state,
                d_key,
                true,
                &mut write_cpu,
                &mut outcome.flushed,
            )?;
            let bytes = (count * size_of::<i64>()) as u64;
            if state.spans.iter().all(|s| s.key != d_key) {
                self.enforce_quota(
                    &mut state,
                    bytes,
                    &protected,
                    &mut write_cpu,
                    &mut outcome.flushed,
                )?;
            }

            let idx_a = state.spans.iter().position(|s| s.key == a_key).unwrap();
            let idx_b = if b_key == a_key {
                idx_a
            } else {
                let _ = idx_b;
                state.spans.iter().position(|s| s.key == b_key).unwrap()
            };

            let out_buf = self.take_storage_buf(&mut state, bytes);
            let pipeline = match op {
                W27BinOp::Add => &self.engine.add_w27,
                W27BinOp::Sub => &self.engine.sub_w27,
                W27BinOp::Mul => &self.engine.mul_w27,
            };
            {
                let ResidentState {
                    spans,
                    pending,
                    free_pool,
                    ..
                } = &mut *state;
                pending.record_binop(
                    &self.engine.device,
                    &self.engine.queue,
                    pipeline,
                    &spans[idx_a].buf,
                    &spans[idx_b].buf,
                    &out_buf,
                    bytes,
                    count,
                    free_pool,
                );
            }

            state.clock += 1;
            let tick = state.clock;
            if let Some(pos) = state.spans.iter().position(|s| s.key == d_key) {
                let old = std::mem::replace(&mut state.spans[pos].buf, out_buf);
                let was_exported = state.spans[pos].exported;
                state.spans[pos].exported = false;
                state.spans[pos].dirty = true;
                state.spans[pos].last_use = tick;
                if !was_exported {
                    Self::recycle_buf(&mut state, bytes, old);
                }
            } else {
                state.total_bytes += bytes;
                state.spans.push(ResidentSpan {
                    key: d_key,
                    buf: out_buf,
                    bytes,
                    dirty: true,
                    exported: false,
                    last_use: tick,
                });
            }
            Ok(())
        })();

        self.sync_flags(&state);
        outcome.resident_bytes = state.total_bytes;
        res.map(|()| outcome)
    }

    pub fn flush_overlapping_trits(
        &self,
        start: i64,
        len_trits: i64,
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<Vec<(i64, i64)>, String> {
        if !self.has_any() {
            return Ok(Vec::new());
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let mut flushed = Vec::new();
        let mut i = 0;
        let res = (|| -> Result<(), String> {
            while i < state.spans.len() {
                let key = state.spans[i].key;
                if spans_overlap(key.0, (key.1 * 27) as i64, start, len_trits) {
                    if state.spans[i].dirty {
                        self.download_span(&mut state, i, &mut write_cpu, &mut flushed)?;
                    }
                    let removed = state.spans.swap_remove(i);
                    state.total_bytes -= removed.bytes;
                    Self::retire_span_buf(&mut state, removed);
                } else {
                    i += 1;
                }
            }
            Ok(())
        })();
        self.sync_flags(&state);
        res.map(|()| flushed)
    }

    pub fn flush_dirty(
        &self,
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<Vec<(i64, i64)>, String> {
        if !self.has_dirty() {
            return Ok(Vec::new());
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let mut flushed = Vec::new();
        let res = (|| -> Result<(), String> {
            for i in 0..state.spans.len() {
                if state.spans[i].dirty {
                    self.download_span(&mut state, i, &mut write_cpu, &mut flushed)?;
                }
            }
            Ok(())
        })();
        self.sync_flags(&state);
        res.map(|()| flushed)
    }

    pub fn invalidate_all(
        &self,
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<Vec<(i64, i64)>, String> {
        if !self.has_any() {
            return Ok(Vec::new());
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let mut flushed = Vec::new();
        let res = (|| -> Result<(), String> {
            for i in 0..state.spans.len() {
                if state.spans[i].dirty {
                    self.download_span(&mut state, i, &mut write_cpu, &mut flushed)?;
                }
            }
            for s in std::mem::take(&mut state.spans) {
                state.total_bytes -= s.bytes;
                Self::retire_span_buf(&mut state, s);
            }
            if state.pending.has_pending() {
                let ResidentState {
                    pending, free_pool, ..
                } = &mut *state;
                pending.submit(&self.engine.queue, free_pool);
            }
            Ok(())
        })();
        self.sync_flags(&state);
        res.map(|()| flushed)
    }
}
