//! Reusable `wgpu` buffer pool and compute dispatch kernels for `btvm-gpu`.

use std::sync::mpsc;

use wgpu::BufferUsages;

use crate::{GpuEngine, LogicOp, WORKGROUP_SIZE};

const GPU_MAX_INT_ELEMS: usize = 1 << 20;
const GPU_MAX_TRIT_BYTES: usize = 4 << 20;

#[derive(Default)]
pub(crate) struct ScratchBuffers {
    in_a: Option<SlotBuf>,
    in_b: Option<SlotBuf>,
    in_c: Option<SlotBuf>,
    out: Option<SlotBuf>,
    staging: Option<SlotBuf>,
    params: Option<wgpu::Buffer>,
    lut_params: Option<wgpu::Buffer>,
    pack_a: Vec<u8>,
    pack_b: Vec<u8>,
    pack_c: Vec<u8>,
    pack_out: Vec<u8>,
}

struct SlotBuf {
    buf: wgpu::Buffer,
    capacity: u64,
}

fn ensure_slot<'a>(
    device: &wgpu::Device,
    slot: &'a mut Option<SlotBuf>,
    min_bytes: u64,
    usage: BufferUsages,
    label: &str,
) -> &'a wgpu::Buffer {
    let needed = min_bytes.max(4).next_multiple_of(4);
    let realloc = match slot {
        Some(existing) => existing.capacity < needed,
        None => true,
    };
    if realloc {
        let cap = needed.next_power_of_two().max(4096);
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: cap,
            usage,
            mapped_at_creation: false,
        });
        *slot = Some(SlotBuf { buf, capacity: cap });
    }
    &slot.as_ref().unwrap().buf
}

fn ensure_uniform<'a>(
    device: &wgpu::Device,
    slot: &'a mut Option<wgpu::Buffer>,
    size: u64,
    label: &str,
) -> &'a wgpu::Buffer {
    slot.get_or_insert_with(|| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    })
}

fn fill_padded_i8(dst: &mut Vec<u8>, src: &[i8]) {
    dst.clear();
    dst.extend_from_slice(bytemuck::cast_slice(src));
    let padded = dst.len().next_multiple_of(4).max(4);
    dst.resize(padded, 0);
}

fn fill_padded_u8(dst: &mut Vec<u8>, src: &[u8]) {
    dst.clear();
    dst.extend_from_slice(src);
    let padded = dst.len().next_multiple_of(4).max(4);
    dst.resize(padded, 0);
}

fn readback_bytes(
    device: &wgpu::Device,
    staging: &wgpu::Buffer,
    size: u64,
    dst: &mut [u8],
) -> Result<(), String> {
    let slice = staging.slice(..size);
    let (tx, rx) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| format!("wgpu device poll error: {e:?}"))?;
    rx.recv()
        .map_err(|e| format!("wgpu map channel error: {e}"))?
        .map_err(|e| format!("wgpu buffer map error: {e:?}"))?;
    {
        let view = slice
            .get_mapped_range()
            .map_err(|e| format!("wgpu mapped range error: {e:?}"))?;
        dst.copy_from_slice(&view[..dst.len()]);
    }
    staging.unmap();
    Ok(())
}

impl GpuEngine {
    fn submit_and_copy(
        &self,
        pipeline: &wgpu::ComputePipeline,
        entries: &[wgpu::BindGroupEntry<'_>],
        workgroups: u32,
        out_buf: &wgpu::Buffer,
        staging: &wgpu::Buffer,
        copy_bytes: u64,
    ) {
        let bgl = pipeline.get_bind_group_layout(0);
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &bgl,
            entries,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(workgroups, 1, 1);
        }
        encoder.copy_buffer_to_buffer(out_buf, 0, staging, 0, copy_bytes);
        self.queue.submit([encoder.finish()]);
    }

    pub(crate) fn dispatch_w27_binop(
        &self,
        pipeline: &wgpu::ComputePipeline,
        out: &mut [i64],
        a: &[i64],
        b: &[i64],
    ) -> Result<(), String> {
        if out.len() != a.len() || out.len() != b.len() {
            return Err("mismatched w27 slice lengths".into());
        }
        if out.is_empty() {
            return Ok(());
        }
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        for start in (0..out.len()).step_by(GPU_MAX_INT_ELEMS) {
            let n = (out.len() - start).min(GPU_MAX_INT_ELEMS);
            let bytes = (n * size_of::<i64>()) as u64;
            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_a",
            );
            let buf_b = ensure_slot(
                &self.device,
                &mut sb.in_b,
                bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_b",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let params = ensure_uniform(&self.device, &mut sb.params, 16, "btvm_params");

            self.queue
                .write_buffer(buf_a, 0, bytemuck::cast_slice(&a[start..start + n]));
            self.queue
                .write_buffer(buf_b, 0, bytemuck::cast_slice(&b[start..start + n]));
            let p: [u32; 4] = [n as u32, 0, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_b,
                        offset: 0,
                        size: wgpu::BufferSize::new(bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ];
            let groups = (n as u32).div_ceil(WORKGROUP_SIZE);
            self.submit_and_copy(pipeline, &entries, groups, buf_out, staging, bytes);
            readback_bytes(
                &self.device,
                staging,
                bytes,
                bytemuck::cast_slice_mut(&mut out[start..start + n]),
            )?;
        }
        Ok(())
    }

    pub(crate) fn dispatch_sum_w27(&self, lhs: &[i64]) -> Result<i128, String> {
        if lhs.is_empty() {
            return Ok(0);
        }
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        let mut total = 0i128;
        for start in (0..lhs.len()).step_by(GPU_MAX_INT_ELEMS) {
            let n = (lhs.len() - start).min(GPU_MAX_INT_ELEMS);
            let groups = (n as u32).div_ceil(WORKGROUP_SIZE);
            let in_bytes = (n * size_of::<i64>()) as u64;
            let out_bytes = (groups as usize * size_of::<i64>()) as u64;

            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                in_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_a",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                out_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                out_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let params = ensure_uniform(&self.device, &mut sb.params, 16, "btvm_params");

            self.queue
                .write_buffer(buf_a, 0, bytemuck::cast_slice(&lhs[start..start + n]));
            let p: [u32; 4] = [n as u32, 0, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(in_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(out_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params.as_entire_binding(),
                },
            ];
            self.submit_and_copy(&self.sum_w27, &entries, groups, buf_out, staging, out_bytes);
            sb.pack_out.resize(out_bytes as usize, 0);
            readback_bytes(&self.device, staging, out_bytes, &mut sb.pack_out)?;
            let partials: &[i64] = bytemuck::cast_slice(&sb.pack_out);
            total += partials.iter().copied().map(i128::from).sum::<i128>();
        }
        Ok(total)
    }

    pub(crate) fn dispatch_tdot_w27(&self, lhs: &[i64], weights: &[i8]) -> Result<i128, String> {
        if lhs.len() != weights.len() {
            return Err("mismatched tdot_w27 slice lengths".into());
        }
        if lhs.is_empty() {
            return Ok(0);
        }
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        let mut total = 0i128;
        for start in (0..lhs.len()).step_by(GPU_MAX_INT_ELEMS) {
            let n = (lhs.len() - start).min(GPU_MAX_INT_ELEMS);
            let groups = (n as u32).div_ceil(WORKGROUP_SIZE);
            let in_bytes = (n * size_of::<i64>()) as u64;
            fill_padded_i8(&mut sb.pack_b, &weights[start..start + n]);
            let w_bytes = sb.pack_b.len() as u64;
            let out_bytes = (groups as usize * size_of::<i64>()) as u64;

            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                in_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_a",
            );
            let buf_b = ensure_slot(
                &self.device,
                &mut sb.in_b,
                w_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_w",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                out_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                out_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let params = ensure_uniform(&self.device, &mut sb.params, 16, "btvm_params");

            self.queue
                .write_buffer(buf_a, 0, bytemuck::cast_slice(&lhs[start..start + n]));
            self.queue.write_buffer(buf_b, 0, &sb.pack_b);
            let p: [u32; 4] = [n as u32, 0, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(in_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_b,
                        offset: 0,
                        size: wgpu::BufferSize::new(w_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(out_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ];
            self.submit_and_copy(
                &self.tdot_w27,
                &entries,
                groups,
                buf_out,
                staging,
                out_bytes,
            );
            sb.pack_out.resize(out_bytes as usize, 0);
            readback_bytes(&self.device, staging, out_bytes, &mut sb.pack_out)?;
            let partials: &[i64] = bytemuck::cast_slice(&sb.pack_out);
            total += partials.iter().copied().map(i128::from).sum::<i128>();
        }
        Ok(total)
    }

    pub(crate) fn dispatch_dot_w27(&self, lhs: &[i64], rhs: &[i64]) -> Result<i128, String> {
        if lhs.len() != rhs.len() {
            return Err("mismatched dot_w27 slice lengths".into());
        }
        if lhs.is_empty() {
            return Ok(0);
        }
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        let mut total = 0i128;
        for start in (0..lhs.len()).step_by(GPU_MAX_INT_ELEMS) {
            let n = (lhs.len() - start).min(GPU_MAX_INT_ELEMS);
            let groups = (n as u32).div_ceil(WORKGROUP_SIZE);
            let in_bytes = (n * size_of::<i64>()) as u64;
            let out_bytes = (groups as usize * 16) as u64;

            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                in_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_a",
            );
            let buf_b = ensure_slot(
                &self.device,
                &mut sb.in_b,
                in_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_b",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                out_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                out_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let params = ensure_uniform(&self.device, &mut sb.params, 16, "btvm_params");

            self.queue
                .write_buffer(buf_a, 0, bytemuck::cast_slice(&lhs[start..start + n]));
            self.queue
                .write_buffer(buf_b, 0, bytemuck::cast_slice(&rhs[start..start + n]));
            let p: [u32; 4] = [n as u32, 0, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(in_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_b,
                        offset: 0,
                        size: wgpu::BufferSize::new(in_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(out_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ];
            self.submit_and_copy(&self.dot_w27, &entries, groups, buf_out, staging, out_bytes);
            sb.pack_out.resize(out_bytes as usize, 0);
            readback_bytes(&self.device, staging, out_bytes, &mut sb.pack_out)?;
            let words: &[[u32; 4]] = bytemuck::cast_slice(&sb.pack_out);
            for &[w0, w1, w2, w3] in words {
                let raw = u128::from(w0)
                    | (u128::from(w1) << 32)
                    | (u128::from(w2) << 64)
                    | (u128::from(w3) << 96);
                total += raw as i128;
            }
        }
        Ok(total)
    }

    pub(crate) fn dispatch_lut3(
        &self,
        out: &mut [i8],
        b: &[i8],
        c: &[i8],
        table: &[i8; 27],
    ) -> Result<(), String> {
        if out.len() != b.len() || out.len() != c.len() {
            return Err("mismatched lut3 slice lengths".into());
        }
        if out.is_empty() {
            return Ok(());
        }
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        for start in (0..out.len()).step_by(GPU_MAX_TRIT_BYTES) {
            let n = (out.len() - start).min(GPU_MAX_TRIT_BYTES);
            fill_padded_i8(&mut sb.pack_a, &out[start..start + n]);
            fill_padded_i8(&mut sb.pack_b, &b[start..start + n]);
            fill_padded_i8(&mut sb.pack_c, &c[start..start + n]);
            let padded_bytes = sb.pack_a.len() as u64;
            let count_words = (sb.pack_a.len() / 4) as u32;

            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_lut_a",
            );
            let buf_b = ensure_slot(
                &self.device,
                &mut sb.in_b,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_lut_b",
            );
            let buf_c = ensure_slot(
                &self.device,
                &mut sb.in_c,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_lut_c",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_lut_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                padded_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let lut_u = ensure_uniform(&self.device, &mut sb.lut_params, 144, "btvm_lut_uniform");

            self.queue.write_buffer(buf_a, 0, &sb.pack_a);
            self.queue.write_buffer(buf_b, 0, &sb.pack_b);
            self.queue.write_buffer(buf_c, 0, &sb.pack_c);

            let mut u_words = [0i32; 36];
            u_words[0] = count_words as i32;
            for (i, &v) in table.iter().enumerate() {
                u_words[4 + i] = i32::from(v);
            }
            self.queue
                .write_buffer(lut_u, 0, bytemuck::cast_slice(&u_words));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_b,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_c,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: lut_u.as_entire_binding(),
                },
            ];
            let groups = count_words.div_ceil(WORKGROUP_SIZE);
            self.submit_and_copy(&self.lut3, &entries, groups, buf_out, staging, padded_bytes);
            sb.pack_out.resize(padded_bytes as usize, 0);
            readback_bytes(&self.device, staging, padded_bytes, &mut sb.pack_out)?;
            let out_bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut out[start..start + n]);
            out_bytes.copy_from_slice(&sb.pack_out[..n]);
        }
        Ok(())
    }

    pub(crate) fn dispatch_packed_not(&self, bytes: &mut [u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        for start in (0..bytes.len()).step_by(GPU_MAX_TRIT_BYTES) {
            let n = (bytes.len() - start).min(GPU_MAX_TRIT_BYTES);
            fill_padded_u8(&mut sb.pack_a, &bytes[start..start + n]);
            let padded_bytes = sb.pack_a.len() as u64;
            let count_words = (sb.pack_a.len() / 4) as u32;

            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_pnot_in",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_pnot_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                padded_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let params = ensure_uniform(&self.device, &mut sb.params, 16, "btvm_params");

            self.queue.write_buffer(buf_a, 0, &sb.pack_a);
            let p: [u32; 4] = [count_words, 0, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params.as_entire_binding(),
                },
            ];
            let groups = count_words.div_ceil(WORKGROUP_SIZE);
            self.submit_and_copy(
                &self.packed_not,
                &entries,
                groups,
                buf_out,
                staging,
                padded_bytes,
            );
            sb.pack_out.resize(padded_bytes as usize, 0);
            readback_bytes(&self.device, staging, padded_bytes, &mut sb.pack_out)?;
            bytes[start..start + n].copy_from_slice(&sb.pack_out[..n]);
        }
        Ok(())
    }

    pub(crate) fn dispatch_packed_logic(
        &self,
        op: LogicOp,
        dst: &mut [u8],
        rhs: &[u8],
    ) -> Result<(), String> {
        if dst.len() != rhs.len() {
            return Err("mismatched packed_logic slice lengths".into());
        }
        if dst.is_empty() {
            return Ok(());
        }
        let op_code = match op {
            LogicOp::And => 0u32,
            LogicOp::Or => 1u32,
            LogicOp::Xor => 2u32,
        };
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        for start in (0..dst.len()).step_by(GPU_MAX_TRIT_BYTES) {
            let n = (dst.len() - start).min(GPU_MAX_TRIT_BYTES);
            fill_padded_u8(&mut sb.pack_a, &dst[start..start + n]);
            fill_padded_u8(&mut sb.pack_b, &rhs[start..start + n]);
            let padded_bytes = sb.pack_a.len() as u64;
            let count_words = (sb.pack_a.len() / 4) as u32;

            let buf_a = ensure_slot(
                &self.device,
                &mut sb.in_a,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_plog_a",
            );
            let buf_b = ensure_slot(
                &self.device,
                &mut sb.in_b,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_plog_b",
            );
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                padded_bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_SRC,
                "btvm_plog_out",
            );
            let staging = ensure_slot(
                &self.device,
                &mut sb.staging,
                padded_bytes,
                BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                "btvm_staging",
            );
            let params = ensure_uniform(&self.device, &mut sb.params, 16, "btvm_params");

            self.queue.write_buffer(buf_a, 0, &sb.pack_a);
            self.queue.write_buffer(buf_b, 0, &sb.pack_b);
            let p: [u32; 4] = [count_words, op_code, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_a,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_b,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: buf_out,
                        offset: 0,
                        size: wgpu::BufferSize::new(padded_bytes),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ];
            let groups = count_words.div_ceil(WORKGROUP_SIZE);
            self.submit_and_copy(
                &self.packed_logic,
                &entries,
                groups,
                buf_out,
                staging,
                padded_bytes,
            );
            sb.pack_out.resize(padded_bytes as usize, 0);
            readback_bytes(&self.device, staging, padded_bytes, &mut sb.pack_out)?;
            dst[start..start + n].copy_from_slice(&sb.pack_out[..n]);
        }
        Ok(())
    }
}
