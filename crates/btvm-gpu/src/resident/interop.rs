//! Zero-copy VRAM buffer export/import and host-driven memory trimming for `ResidentSession`.

use wgpu::BufferUsages;

use super::{ResidentBufferView, ResidentSession, ResidentSpan, ResidentState};
use crate::ops::GPU_MAX_INT_ELEMS;

type SpanList = Vec<(i64, i64)>;

impl ResidentSession {
    /// Submits any deferred resident compute command encoder without waiting for completion.
    pub fn flush_pending(&self) -> Option<wgpu::SubmissionIndex> {
        let mut state = self.state.lock().ok()?;
        if !state.pending.has_pending() {
            return None;
        }
        let ResidentState {
            pending, free_pool, ..
        } = &mut *state;
        pending.submit(&self.engine.queue, free_pool)
    }

    /// Borrows an already GPU-resident `W27` span without copying to CPU memory.
    ///
    /// Flushes pending GPU compute submissions onto the shared queue and marks the span
    /// exported (Copy-On-Write) so later VM writes allocate a fresh buffer instead of mutating
    /// or recycling the borrowed handle while a render pass may still read it.
    pub fn borrow_buffer(
        &self,
        start: i64,
        count: usize,
        is_host_dirty: impl Fn(i64, i64) -> bool,
        mut read_cpu: impl FnMut(i64, &mut [i64]),
    ) -> Result<Option<(ResidentBufferView, SpanList)>, String> {
        if count == 0 || count > GPU_MAX_INT_ELEMS || !self.has_any() {
            return Ok(None);
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let key = (start, count);
        let Some(pos) = state.spans.iter().position(|s| s.key == key) else {
            return Ok(None);
        };

        let mut uploaded = Vec::new();
        let len_trits = (count * 27) as i64;
        if !state.spans[pos].dirty && is_host_dirty(start, len_trits) {
            let bytes = state.spans[pos].bytes;
            if state.pending.has_pending() {
                let ResidentState {
                    pending, free_pool, ..
                } = &mut *state;
                pending.submit(&self.engine.queue, free_pool);
            }
            if state.spans[pos].exported {
                state.spans[pos].buf = self.take_storage_buf(&mut state, bytes);
                state.spans[pos].exported = false;
            }
            state.cpu_scratch.resize(count, 0);
            read_cpu(start, &mut state.cpu_scratch[..count]);
            self.engine.queue.write_buffer(
                &state.spans[pos].buf,
                0,
                bytemuck::cast_slice(&state.cpu_scratch[..count]),
            );
            uploaded.push((start, len_trits));
        }

        let submission = if state.pending.has_pending() {
            let ResidentState {
                pending, free_pool, ..
            } = &mut *state;
            pending.submit(&self.engine.queue, free_pool)
        } else {
            None
        };

        state.clock += 1;
        state.spans[pos].last_use = state.clock;
        state.spans[pos].exported = true;
        let view = ResidentBufferView {
            buffer: state.spans[pos].buf.clone(),
            byte_len: state.spans[pos].bytes,
            count,
            dirty: state.spans[pos].dirty,
            submission,
        };
        Ok(Some((view, uploaded)))
    }

    /// Ensures a `W27` span is resident in VRAM (uploading from host if missing/stale) and returns
    /// a zero-copy GPU handle plus `(uploaded, flushed)` spans for `BankResidency` coherency.
    pub fn ensure_buffer(
        &self,
        start: i64,
        count: usize,
        is_host_dirty: impl Fn(i64, i64) -> bool,
        mut read_cpu: impl FnMut(i64, &mut [i64]),
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<(ResidentBufferView, SpanList, SpanList), String> {
        if count == 0 || count > GPU_MAX_INT_ELEMS {
            return Err("count out of single-dispatch resident bounds".into());
        }
        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let key = (start, count);
        let protected = [key];
        let mut uploaded = Vec::new();
        let mut flushed = Vec::new();
        let pos = self.ensure_input(
            &mut state,
            key,
            &is_host_dirty,
            &mut read_cpu,
            &mut write_cpu,
            &mut uploaded,
            &mut flushed,
            &protected,
        )?;
        let submission = if state.pending.has_pending() {
            let ResidentState {
                pending, free_pool, ..
            } = &mut *state;
            pending.submit(&self.engine.queue, free_pool)
        } else {
            None
        };
        state.spans[pos].exported = true;
        let view = ResidentBufferView {
            buffer: state.spans[pos].buf.clone(),
            byte_len: state.spans[pos].bytes,
            count,
            dirty: state.spans[pos].dirty,
            submission,
        };
        self.sync_flags(&state);
        Ok((view, uploaded, flushed))
    }

    /// Registers an externally produced `wgpu::Buffer` (e.g. from a game compute shader) as the
    /// authoritative GPU-resident backing store for `(start, count)` without CPU round-tripping.
    pub fn import_buffer(
        &self,
        start: i64,
        count: usize,
        buffer: wgpu::Buffer,
        dirty_on_device: bool,
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<Vec<(i64, i64)>, String> {
        if count == 0 || count > GPU_MAX_INT_ELEMS {
            return Err("count out of single-dispatch resident bounds".into());
        }
        let bytes = (count * size_of::<i64>()) as u64;
        if buffer.size() < bytes {
            return Err("imported wgpu::Buffer is smaller than span byte size".into());
        }
        let required = BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST;
        if !buffer.usage().contains(required) {
            return Err(
                "imported wgpu::Buffer must include STORAGE | COPY_SRC | COPY_DST usages".into(),
            );
        }

        let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
        let mut flushed = Vec::new();
        let key = (start, count);
        let res = (|| -> Result<(), String> {
            self.evict_overlapping(&mut state, key, false, &mut write_cpu, &mut flushed)?;
            self.enforce_quota(&mut state, bytes, &[], &mut write_cpu, &mut flushed)?;
            state.clock += 1;
            let tick = state.clock;
            state.total_bytes += bytes;
            state.spans.push(ResidentSpan {
                key,
                buf: buffer,
                bytes,
                dirty: dirty_on_device,
                exported: true,
                last_use: tick,
            });
            Ok(())
        })();
        self.sync_flags(&state);
        res.map(|()| flushed)
    }

    /// Evicts resident spans (clean first, then dirty LRU) and shrinks internal GPU buffer pools
    /// until resident VRAM is at or below `target_bytes`. Passing `0` releases all resident and
    /// transient GPU buffers owned by this session and engine scratch pool.
    pub fn trim_to(
        &self,
        target_bytes: u64,
        mut write_cpu: impl FnMut(i64, &[i64]),
    ) -> Result<Vec<(i64, i64)>, String> {
        let mut flushed = Vec::new();
        {
            let mut state = self.state.lock().map_err(|_| "gpu lock poisoned")?;
            let res = (|| -> Result<(), String> {
                while state.total_bytes > target_bytes && !state.spans.is_empty() {
                    let clean_victim = state
                        .spans
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| !s.dirty)
                        .min_by_key(|(_, s)| s.last_use)
                        .map(|(i, _)| i);
                    let victim = clean_victim.or_else(|| {
                        state
                            .spans
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, s)| s.last_use)
                            .map(|(i, _)| i)
                    });
                    let Some(idx) = victim else {
                        break;
                    };
                    if state.spans[idx].dirty {
                        self.download_span(&mut state, idx, &mut write_cpu, &mut flushed)?;
                    }
                    let removed = state.spans.swap_remove(idx);
                    state.total_bytes -= removed.bytes;
                    Self::retire_span_buf(&mut state, removed);
                }
                if target_bytes == 0 {
                    if state.pending.has_pending() {
                        let ResidentState {
                            pending, free_pool, ..
                        } = &mut *state;
                        pending.submit(&self.engine.queue, free_pool);
                    }
                    state.w_buf = None;
                    state.out_reduce = None;
                    state.staging = None;
                    state.pending.release_resources();
                }
                state.free_pool.clear();
                Ok(())
            })();
            self.sync_flags(&state);
            res?;
        }
        if target_bytes == 0 {
            self.engine.release_scratch();
        }
        Ok(flushed)
    }
}
