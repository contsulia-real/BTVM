//! Cross-instruction GPU VRAM resident buffer pool coherent with `BankResidency`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use wgpu::BufferUsages;

use crate::ops::{
    GPU_MAX_INT_ELEMS, SlotBuf, buf_entry, ensure_slot, ensure_uniform, fill_padded_i8,
    readback_bytes,
};
use crate::{GpuEngine, WORKGROUP_SIZE};

const MAX_RESIDENT_SPANS: usize = 32;
const MAX_RESIDENT_BYTES: u64 = 128 << 20;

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
}

#[derive(Debug, Default)]
pub struct ReduceOutcome {
    pub total: i128,
    pub uploaded: Vec<(i64, i64)>,
    pub flushed: Vec<(i64, i64)>,
}

struct ResidentSpan {
    key: (i64, usize),
    buf: wgpu::Buffer,
    bytes: u64,
    dirty: bool,
    last_use: u64,
}

#[derive(Default)]
struct ResidentState {
    spans: Vec<ResidentSpan>,
    free_pool: Vec<(u64, wgpu::Buffer)>,
    total_bytes: u64,
    clock: u64,
    w_buf: Option<SlotBuf>,
    out_reduce: Option<SlotBuf>,
    staging: Option<SlotBuf>,
    params: Option<wgpu::Buffer>,
    cpu_scratch: Vec<i64>,
    w_pack: Vec<u8>,
    read_bytes: Vec<u8>,
}

/// Manages GPU-resident `W27` vector spans across consecutive BTVM vector instructions.
pub struct ResidentSession {
    engine: &'static GpuEngine,
    has_dirty: AtomicBool,
    has_any: AtomicBool,
    state: Mutex<ResidentState>,
}

#[inline]
fn spans_overlap(a_start: i64, a_len: i64, b_start: i64, b_len: i64) -> bool {
    a_start < b_start + b_len && b_start < a_start + a_len
}

impl ResidentSession {
    pub fn new(engine: &'static GpuEngine) -> Self {
        Self {
            engine,
            has_dirty: AtomicBool::new(false),
            has_any: AtomicBool::new(false),
            state: Mutex::new(ResidentState::default()),
        }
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
            usage: BufferUsages::STORAGE | BufferUsages::COPY_DST | BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    }

    fn recycle_buf(state: &mut ResidentState, bytes: u64, buf: wgpu::Buffer) {
        if state.free_pool.len() < 8 {
            state.free_pool.push((bytes, buf));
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
        let staging = ensure_slot(
            &self.engine.device,
            &mut state.staging,
            bytes,
            BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            "btvm_res_staging",
        );
        let mut enc = self
            .engine
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_buffer_to_buffer(&state.spans[idx].buf, 0, staging, 0, bytes);
        self.engine.queue.submit([enc.finish()]);
        state.cpu_scratch.resize(count, 0);
        readback_bytes(
            &self.engine.device,
            staging,
            bytes,
            bytemuck::cast_slice_mut(&mut state.cpu_scratch[..count]),
        )?;
        write_cpu(start, &state.cpu_scratch[..count]);
        state.spans[idx].dirty = false;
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
                Self::recycle_buf(state, removed.bytes, removed.buf);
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
        while state.spans.len() >= MAX_RESIDENT_SPANS
            || state.total_bytes + extra_bytes > MAX_RESIDENT_BYTES
        {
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
            Self::recycle_buf(state, removed.bytes, removed.buf);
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
            ensure_uniform(&self.engine.device, &mut state.params, 16, "btvm_params");
            let params = state.params.as_ref().unwrap();
            let p: [u32; 4] = [count as u32, 0, 0, 0];
            self.engine
                .queue
                .write_buffer(params, 0, bytemuck::cast_slice(&p));

            let pipeline = match op {
                W27BinOp::Add => &self.engine.add_w27,
                W27BinOp::Sub => &self.engine.sub_w27,
                W27BinOp::Mul => &self.engine.mul_w27,
            };
            let bgl = pipeline.get_bind_group_layout(0);
            let bg = self
                .engine
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &bgl,
                    entries: &[
                        buf_entry(0, &state.spans[idx_a].buf, bytes),
                        buf_entry(1, &state.spans[idx_b].buf, bytes),
                        buf_entry(2, &out_buf, bytes),
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: params.as_entire_binding(),
                        },
                    ],
                });
            let mut enc = self
                .engine
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
            {
                let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: None,
                    timestamp_writes: None,
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &bg, &[]);
                pass.dispatch_workgroups((count as u32).div_ceil(WORKGROUP_SIZE), 1, 1);
            }
            self.engine.queue.submit([enc.finish()]);

            state.clock += 1;
            let tick = state.clock;
            if let Some(pos) = state.spans.iter().position(|s| s.key == d_key) {
                let old = std::mem::replace(&mut state.spans[pos].buf, out_buf);
                state.spans[pos].dirty = true;
                state.spans[pos].last_use = tick;
                Self::recycle_buf(&mut state, bytes, old);
            } else {
                state.total_bytes += bytes;
                state.spans.push(ResidentSpan {
                    key: d_key,
                    buf: out_buf,
                    bytes,
                    dirty: true,
                    last_use: tick,
                });
            }
            Ok(())
        })();

        self.sync_flags(&state);
        res.map(|()| outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn exec_w27_reduce(
        &self,
        op: W27ReduceOp,
        lhs: i64,
        rhs: Option<i64>,
        weights: Option<&[i8]>,
        count: usize,
        is_host_dirty: impl Fn(i64, i64) -> bool,
        mut read_cpu: impl FnMut(i64, &mut [i64]),
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<ReduceOutcome, String> {
        if count == 0 || count > GPU_MAX_INT_ELEMS {
            return Err("count out of single-dispatch resident bounds".into());
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let mut uploaded = Vec::new();
        let mut flushed = Vec::new();
        let lhs_key = (lhs, count);
        let rhs_key = rhs.map(|r| (r, count));

        let res = (|| -> Result<i128, String> {
            let protected: Vec<(i64, usize)> =
                [Some(lhs_key), rhs_key].into_iter().flatten().collect();
            self.ensure_input(
                &mut state,
                lhs_key,
                &is_host_dirty,
                &mut read_cpu,
                &mut write_cpu,
                &mut uploaded,
                &mut flushed,
                &protected,
            )?;
            if op == W27ReduceOp::Dot
                && let Some(rk) = rhs_key
                && rk != lhs_key
            {
                self.ensure_input(
                    &mut state,
                    rk,
                    &is_host_dirty,
                    &mut read_cpu,
                    &mut write_cpu,
                    &mut uploaded,
                    &mut flushed,
                    &protected,
                )?;
            }

            let idx_a = state.spans.iter().position(|s| s.key == lhs_key).unwrap();
            let groups = (count as u32).div_ceil(WORKGROUP_SIZE);
            let in_bytes = (count * size_of::<i64>()) as u64;
            let out_bytes = if op == W27ReduceOp::Dot {
                (groups as usize * 16) as u64
            } else {
                (groups as usize * size_of::<i64>()) as u64
            };

            ensure_slot(
                &self.engine.device,
                &mut state.out_reduce,
                out_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_res_red_out",
            );
            ensure_slot(
                &self.engine.device,
                &mut state.staging,
                out_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_res_staging",
            );
            ensure_uniform(&self.engine.device, &mut state.params, 16, "btvm_params");
            let p: [u32; 4] = [count as u32, 0, 0, 0];
            self.engine.queue.write_buffer(
                state.params.as_ref().unwrap(),
                0,
                bytemuck::cast_slice(&p),
            );

            if op == W27ReduceOp::Tdot {
                let wt = weights.ok_or("tdot missing weights")?;
                fill_padded_i8(&mut state.w_pack, wt);
                let w_bytes = state.w_pack.len() as u64;
                ensure_slot(
                    &self.engine.device,
                    &mut state.w_buf,
                    w_bytes,
                    BufferUsages::STORAGE | BufferUsages::COPY_DST,
                    "btvm_res_tdot_w",
                );
                self.engine.queue.write_buffer(
                    &state.w_buf.as_ref().unwrap().buf,
                    0,
                    &state.w_pack,
                );
            }

            let out_buf_ref = &state.out_reduce.as_ref().unwrap().buf;
            let staging_ref = &state.staging.as_ref().unwrap().buf;
            let params_ref = state.params.as_ref().unwrap();
            match op {
                W27ReduceOp::Sum => {
                    let entries = [
                        buf_entry(0, &state.spans[idx_a].buf, in_bytes),
                        buf_entry(1, out_buf_ref, out_bytes),
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: params_ref.as_entire_binding(),
                        },
                    ];
                    self.engine.submit_and_copy(
                        &self.engine.sum_w27,
                        &entries,
                        groups,
                        out_buf_ref,
                        staging_ref,
                        out_bytes,
                    );
                }
                W27ReduceOp::Dot => {
                    let rk = rhs_key.ok_or("dot missing rhs")?;
                    let idx_b = state.spans.iter().position(|s| s.key == rk).unwrap();
                    let entries = [
                        buf_entry(0, &state.spans[idx_a].buf, in_bytes),
                        buf_entry(1, &state.spans[idx_b].buf, in_bytes),
                        buf_entry(2, out_buf_ref, out_bytes),
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: params_ref.as_entire_binding(),
                        },
                    ];
                    self.engine.submit_and_copy(
                        &self.engine.dot_w27,
                        &entries,
                        groups,
                        out_buf_ref,
                        staging_ref,
                        out_bytes,
                    );
                }
                W27ReduceOp::Tdot => {
                    let w_bytes = state.w_pack.len() as u64;
                    let w_buf_ref = &state.w_buf.as_ref().unwrap().buf;
                    let entries = [
                        buf_entry(0, &state.spans[idx_a].buf, in_bytes),
                        buf_entry(1, w_buf_ref, w_bytes),
                        buf_entry(2, out_buf_ref, out_bytes),
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: params_ref.as_entire_binding(),
                        },
                    ];
                    self.engine.submit_and_copy(
                        &self.engine.tdot_w27,
                        &entries,
                        groups,
                        out_buf_ref,
                        staging_ref,
                        out_bytes,
                    );
                }
            }

            state.read_bytes.resize(out_bytes as usize, 0);
            let ResidentState {
                staging,
                read_bytes,
                ..
            } = &mut *state;
            readback_bytes(
                &self.engine.device,
                &staging.as_ref().unwrap().buf,
                out_bytes,
                read_bytes,
            )?;
            if op == W27ReduceOp::Dot {
                let words: &[[u32; 4]] = bytemuck::cast_slice(&state.read_bytes);
                Ok(words
                    .iter()
                    .map(|&[w0, w1, w2, w3]| {
                        let raw = u128::from(w0)
                            | (u128::from(w1) << 32)
                            | (u128::from(w2) << 64)
                            | (u128::from(w3) << 96);
                        raw as i128
                    })
                    .sum())
            } else {
                let partials: &[i64] = bytemuck::cast_slice(&state.read_bytes);
                Ok(partials.iter().copied().map(i128::from).sum())
            }
        })();

        self.sync_flags(&state);
        res.map(|total| ReduceOutcome {
            total,
            uploaded,
            flushed,
        })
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
                    Self::recycle_buf(&mut state, removed.bytes, removed.buf);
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
                Self::recycle_buf(&mut state, s.bytes, s.buf);
            }
            Ok(())
        })();
        self.sync_flags(&state);
        res.map(|()| flushed)
    }
}
