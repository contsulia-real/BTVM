//! Deferred GPU command encoder & uniform-ring batching for `ResidentSession`.

use wgpu::BufferUsages;

use crate::WORKGROUP_SIZE;

pub(super) const MAX_BATCH_DISPATCHES: usize = 32;
const PARAMS_STRIDE: u64 = 256;

#[derive(Default)]
pub(super) struct PendingBatch {
    encoder: Option<wgpu::CommandEncoder>,
    dispatches: usize,
    params_ring: Option<wgpu::Buffer>,
    deferred_recycle: Vec<(u64, wgpu::Buffer)>,
}

impl PendingBatch {
    fn ensure_params_ring(&mut self, device: &wgpu::Device) -> &wgpu::Buffer {
        self.params_ring.get_or_insert_with(|| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("btvm_res_params_ring"),
                size: (MAX_BATCH_DISPATCHES as u64) * PARAMS_STRIDE,
                usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        })
    }

    pub(super) fn has_pending(&self) -> bool {
        self.encoder.is_some()
    }

    pub(super) fn defer_recycle(
        &mut self,
        bytes: u64,
        buf: wgpu::Buffer,
        free_pool: &mut Vec<(u64, wgpu::Buffer)>,
    ) {
        if self.encoder.is_some() {
            if self.deferred_recycle.len() < 32 {
                self.deferred_recycle.push((bytes, buf));
            }
        } else if free_pool.len() < 8 {
            free_pool.push((bytes, buf));
        }
    }

    pub(super) fn release_resources(&mut self) {
        self.params_ring = None;
        self.deferred_recycle.clear();
    }

    pub(super) fn submit(
        &mut self,
        queue: &wgpu::Queue,
        free_pool: &mut Vec<(u64, wgpu::Buffer)>,
    ) -> Option<wgpu::SubmissionIndex> {
        let sub = self
            .encoder
            .take()
            .and_then(|enc| queue.submit([enc.finish()]));
        self.dispatches = 0;
        for (bytes, buf) in self.deferred_recycle.drain(..) {
            if free_pool.len() < 8 {
                free_pool.push((bytes, buf));
            }
        }
        sub
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pass(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipeline: &wgpu::ComputePipeline,
        buf_entries: &[wgpu::BindGroupEntry<'_>],
        params_binding: u32,
        params_data: [u32; 4],
        workgroups: u32,
        free_pool: &mut Vec<(u64, wgpu::Buffer)>,
    ) {
        if self.dispatches >= MAX_BATCH_DISPATCHES {
            self.submit(queue, free_pool);
        }
        let slot = self.dispatches;
        let offset = (slot as u64) * PARAMS_STRIDE;
        let ring = self.ensure_params_ring(device);
        queue.write_buffer(ring, offset, bytemuck::cast_slice(&params_data));

        let mut all_entries = Vec::with_capacity(buf_entries.len() + 1);
        all_entries.extend_from_slice(buf_entries);
        all_entries.push(wgpu::BindGroupEntry {
            binding: params_binding,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: ring,
                offset,
                size: wgpu::BufferSize::new(16),
            }),
        });

        let bgl = pipeline.get_bind_group_layout(0);
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &bgl,
            entries: &all_entries,
        });

        let enc = self.encoder.get_or_insert_with(|| {
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None })
        });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(workgroups, 1, 1);
        }
        self.dispatches += 1;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_binop(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipeline: &wgpu::ComputePipeline,
        a_buf: &wgpu::Buffer,
        b_buf: &wgpu::Buffer,
        out_buf: &wgpu::Buffer,
        bytes: u64,
        count: usize,
        free_pool: &mut Vec<(u64, wgpu::Buffer)>,
    ) {
        let entries = [
            crate::ops::buf_entry(0, a_buf, bytes),
            crate::ops::buf_entry(1, b_buf, bytes),
            crate::ops::buf_entry(2, out_buf, bytes),
        ];
        let groups = (count as u32).div_ceil(WORKGROUP_SIZE);
        self.encode_pass(
            device,
            queue,
            pipeline,
            &entries,
            3,
            [count as u32, 0, 0, 0],
            groups,
            free_pool,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_reduce_and_submit(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipeline: &wgpu::ComputePipeline,
        buf_entries: &[wgpu::BindGroupEntry<'_>],
        params_binding: u32,
        count: usize,
        groups: u32,
        out_buf: &wgpu::Buffer,
        staging: &wgpu::Buffer,
        out_bytes: u64,
        free_pool: &mut Vec<(u64, wgpu::Buffer)>,
    ) -> Option<wgpu::SubmissionIndex> {
        self.encode_pass(
            device,
            queue,
            pipeline,
            buf_entries,
            params_binding,
            [count as u32, 0, 0, 0],
            groups,
            free_pool,
        );
        if let Some(ref mut enc) = self.encoder {
            enc.copy_buffer_to_buffer(out_buf, 0, staging, 0, out_bytes);
        }
        self.submit(queue, free_pool)
    }

    pub(super) fn copy_and_submit(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        src: &wgpu::Buffer,
        staging: &wgpu::Buffer,
        bytes: u64,
        free_pool: &mut Vec<(u64, wgpu::Buffer)>,
    ) -> Option<wgpu::SubmissionIndex> {
        let enc = self.encoder.get_or_insert_with(|| {
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None })
        });
        enc.copy_buffer_to_buffer(src, 0, staging, 0, bytes);
        self.submit(queue, free_pool)
    }
}
