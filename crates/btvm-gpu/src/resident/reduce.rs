//! Resident `W27` reduction dispatch (`SUM`, `DOT`, `TDOT`) with targeted `SubmissionIndex` readback.

use wgpu::BufferUsages;

use super::{ReduceOutcome, ResidentSession, ResidentState, W27ReduceOp};
use crate::WORKGROUP_SIZE;
use crate::ops::{GPU_MAX_INT_ELEMS, buf_entry, ensure_slot, fill_padded_i8, readback_bytes};

impl ResidentSession {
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
        let had_hit = state
            .spans
            .iter()
            .any(|s| s.key == lhs_key || rhs_key.is_some_and(|rk| s.key == rk));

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

            let submission = {
                let ResidentState {
                    spans,
                    w_buf,
                    out_reduce,
                    staging,
                    pending,
                    free_pool,
                    w_pack,
                    ..
                } = &mut *state;
                let out_buf_ref = &out_reduce.as_ref().unwrap().buf;
                let staging_ref = &staging.as_ref().unwrap().buf;
                match op {
                    W27ReduceOp::Sum => {
                        let entries = [
                            buf_entry(0, &spans[idx_a].buf, in_bytes),
                            buf_entry(1, out_buf_ref, out_bytes),
                        ];
                        pending.record_reduce_and_submit(
                            &self.engine.device,
                            &self.engine.queue,
                            &self.engine.sum_w27,
                            &entries,
                            2,
                            count,
                            groups,
                            out_buf_ref,
                            staging_ref,
                            out_bytes,
                            free_pool,
                        )
                    }
                    W27ReduceOp::Dot => {
                        let rk = rhs_key.ok_or("dot missing rhs")?;
                        let idx_b = spans.iter().position(|s| s.key == rk).unwrap();
                        let entries = [
                            buf_entry(0, &spans[idx_a].buf, in_bytes),
                            buf_entry(1, &spans[idx_b].buf, in_bytes),
                            buf_entry(2, out_buf_ref, out_bytes),
                        ];
                        pending.record_reduce_and_submit(
                            &self.engine.device,
                            &self.engine.queue,
                            &self.engine.dot_w27,
                            &entries,
                            3,
                            count,
                            groups,
                            out_buf_ref,
                            staging_ref,
                            out_bytes,
                            free_pool,
                        )
                    }
                    W27ReduceOp::Tdot => {
                        let w_bytes = w_pack.len() as u64;
                        let w_buf_ref = &w_buf.as_ref().unwrap().buf;
                        let entries = [
                            buf_entry(0, &spans[idx_a].buf, in_bytes),
                            buf_entry(1, w_buf_ref, w_bytes),
                            buf_entry(2, out_buf_ref, out_bytes),
                        ];
                        pending.record_reduce_and_submit(
                            &self.engine.device,
                            &self.engine.queue,
                            &self.engine.tdot_w27,
                            &entries,
                            3,
                            count,
                            groups,
                            out_buf_ref,
                            staging_ref,
                            out_bytes,
                            free_pool,
                        )
                    }
                }
            };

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
                submission,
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
        let resident_bytes = state.total_bytes;
        res.map(|total| ReduceOutcome {
            total,
            uploaded,
            flushed,
            resident_hit: had_hit,
            resident_bytes,
        })
    }
}
