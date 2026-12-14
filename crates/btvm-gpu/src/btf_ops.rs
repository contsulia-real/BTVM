//! GPU dispatch helpers for `Float27` and `Float54` BTF arithmetic kernels.

use bytemuck::{Pod, Zeroable};
use wgpu::BufferUsages;

use crate::ops::{buf_entry, ensure_slot, ensure_uniform, readback_bytes};
use crate::{GpuEngine, WORKGROUP_SIZE};

const GPU_MAX_FLOAT_ELEMS: usize = 1 << 18;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
pub struct GpuFloat {
    pub tag: u32,
    pub sign: i32,
    pub exp: i32,
    pub _pad: u32,
    pub mag: [u32; 4],
}

impl GpuFloat {
    pub const TAG_ZERO: u32 = 0;
    pub const TAG_FINITE: u32 = 1;
    pub const TAG_INF: u32 = 2;
    pub const TAG_NAN: u32 = 3;

    #[inline]
    pub const fn zero() -> Self {
        Self {
            tag: Self::TAG_ZERO,
            sign: 0,
            exp: 0,
            _pad: 0,
            mag: [0; 4],
        }
    }

    #[inline]
    pub const fn inf(sign: i8) -> Self {
        Self {
            tag: Self::TAG_INF,
            sign: sign as i32,
            exp: 0,
            _pad: 0,
            mag: [0; 4],
        }
    }

    #[inline]
    pub const fn nan() -> Self {
        Self {
            tag: Self::TAG_NAN,
            sign: 0,
            exp: 0,
            _pad: 0,
            mag: [0; 4],
        }
    }

    #[inline]
    pub const fn finite(sign: i8, mag: u128, exp: i32) -> Self {
        Self {
            tag: Self::TAG_FINITE,
            sign: sign as i32,
            exp,
            _pad: 0,
            mag: [
                mag as u32,
                (mag >> 32) as u32,
                (mag >> 64) as u32,
                (mag >> 96) as u32,
            ],
        }
    }

    #[inline]
    pub const fn mag_u128(self) -> u128 {
        (self.mag[0] as u128)
            | ((self.mag[1] as u128) << 32)
            | ((self.mag[2] as u128) << 64)
            | ((self.mag[3] as u128) << 96)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuFloatFormat {
    Float27,
    Float54,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuFloatOp {
    Fadd,
    Fsub,
    Fmul,
    Fdiv,
    Fsqrt,
}

impl GpuEngine {
    pub fn btf_binop(
        &self,
        op: GpuFloatOp,
        fmt: GpuFloatFormat,
        out: &mut [GpuFloat],
        rhs: &[GpuFloat],
    ) -> Result<(), String> {
        if out.len() != rhs.len() {
            return Err("mismatched btf_binop slice lengths".into());
        }
        if out.is_empty() {
            return Ok(());
        }
        let op_code = match op {
            GpuFloatOp::Fadd => 0u32,
            GpuFloatOp::Fsub => 1u32,
            GpuFloatOp::Fmul => 2u32,
            GpuFloatOp::Fdiv => 3u32,
            GpuFloatOp::Fsqrt => return Err("FSQRT is unary".into()),
        };
        self.dispatch_btf_binop(op_code, fmt, out, rhs)
    }

    pub fn btf_unary(
        &self,
        op: GpuFloatOp,
        fmt: GpuFloatFormat,
        out: &mut [GpuFloat],
    ) -> Result<(), String> {
        if out.is_empty() {
            return Ok(());
        }
        match op {
            GpuFloatOp::Fsqrt => {}
            _ => return Err("unsupported unary BTF op on GPU".into()),
        }
        let fmt_code = match fmt {
            GpuFloatFormat::Float27 => 0u32,
            GpuFloatFormat::Float54 => 1u32,
        };
        let pipeline = self.btf_fsqrt_pipeline();
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        for start in (0..out.len()).step_by(GPU_MAX_FLOAT_ELEMS) {
            let n = (out.len() - start).min(GPU_MAX_FLOAT_ELEMS);
            let bytes = (n * size_of::<GpuFloat>()) as u64;
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST | BufferUsages::COPY_SRC,
                "btvm_btf_out",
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
                .write_buffer(buf_out, 0, bytemuck::cast_slice(&out[start..start + n]));
            let p: [u32; 4] = [n as u32, fmt_code, 0, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                buf_entry(0, buf_out, bytes),
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: params.as_entire_binding(),
                },
            ];
            let groups = (n as u32).div_ceil(WORKGROUP_SIZE);
            let sub = self.submit_and_copy(pipeline, &entries, groups, buf_out, staging, bytes);
            readback_bytes(
                &self.device,
                staging,
                bytes,
                bytemuck::cast_slice_mut(&mut out[start..start + n]),
                sub,
            )?;
        }
        Ok(())
    }

    fn dispatch_btf_binop(
        &self,
        op_code: u32,
        fmt: GpuFloatFormat,
        out: &mut [GpuFloat],
        rhs: &[GpuFloat],
    ) -> Result<(), String> {
        let fmt_code = match fmt {
            GpuFloatFormat::Float27 => 0u32,
            GpuFloatFormat::Float54 => 1u32,
        };
        let pipeline = self.btf_binop_pipeline();
        let mut scratch = self.scratch.lock().map_err(|_| "gpu lock poisoned")?;
        let sb = &mut *scratch;
        for start in (0..out.len()).step_by(GPU_MAX_FLOAT_ELEMS) {
            let n = (out.len() - start).min(GPU_MAX_FLOAT_ELEMS);
            let bytes = (n * size_of::<GpuFloat>()) as u64;
            let buf_out = ensure_slot(
                &self.device,
                &mut sb.out,
                bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST | BufferUsages::COPY_SRC,
                "btvm_btf_out",
            );
            let buf_rhs = ensure_slot(
                &self.device,
                &mut sb.in_b,
                bytes,
                BufferUsages::STORAGE | BufferUsages::COPY_DST,
                "btvm_btf_rhs",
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
                .write_buffer(buf_out, 0, bytemuck::cast_slice(&out[start..start + n]));
            self.queue
                .write_buffer(buf_rhs, 0, bytemuck::cast_slice(&rhs[start..start + n]));
            let p: [u32; 4] = [n as u32, op_code, fmt_code, 0];
            self.queue.write_buffer(params, 0, bytemuck::cast_slice(&p));

            let entries = [
                buf_entry(0, buf_out, bytes),
                buf_entry(1, buf_rhs, bytes),
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params.as_entire_binding(),
                },
            ];
            let groups = (n as u32).div_ceil(WORKGROUP_SIZE);
            let sub = self.submit_and_copy(pipeline, &entries, groups, buf_out, staging, bytes);
            readback_bytes(
                &self.device,
                staging,
                bytes,
                bytemuck::cast_slice_mut(&mut out[start..start + n]),
                sub,
            )?;
        }
        Ok(())
    }
}
