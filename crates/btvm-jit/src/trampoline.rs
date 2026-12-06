//! Audited C-ABI trampolines connecting Cranelift JIT code to `JitHost`.

use crate::ir::{JitHost, M};

#[repr(C)]
pub(crate) struct JitCtx {
    pub host_ptr: *mut (),
    pub vtable: *const HostVtable,
    pub out_pc: i64,
    pub out_fp: i64,
    pub out_steps: u64,
    pub out_kind: u8,
}

#[repr(C)]
pub(crate) struct HostVtable {
    pub check_region_rw: unsafe extern "C" fn(*mut JitCtx, i64, i64, u8) -> u8,
    pub read_checked: unsafe extern "C" fn(*mut JitCtx, i64, u8, *mut u8) -> i64,
    pub write_checked: unsafe extern "C" fn(*mut JitCtx, i64, u8, i64) -> u8,
    pub read_unchecked: unsafe extern "C" fn(*mut JitCtx, i64, u8) -> i64,
    pub write_unchecked: unsafe extern "C" fn(*mut JitCtx, i64, u8, i64),
    pub copy_small_checked: unsafe extern "C" fn(*mut JitCtx, i64, i64, u8) -> u8,
    pub float_op: unsafe extern "C" fn(*mut JitCtx, u8, u8, u8, i64, i64, i64, u8) -> u8,
    pub fcmp_op: unsafe extern "C" fn(*mut JitCtx, u8, i64, i64, i64, i64) -> u8,
    pub mul_mod_w27: unsafe extern "C" fn(i64, i64) -> i64,
    pub mul_mod_width: unsafe extern "C" fn(i64, i64, u8) -> i64,
}

#[inline(always)]
fn pow3_u32(w: u32) -> i128 {
    3i128.pow(w)
}

#[inline(always)]
fn reduce_balanced(x: i128, modulus: i128) -> i64 {
    let residue = x.rem_euclid(modulus);
    if residue > (modulus - 1) / 2 {
        (residue - modulus) as i64
    } else {
        residue as i64
    }
}

pub(crate) unsafe extern "C" fn mul_mod_w27(a: i64, b: i64) -> i64 {
    reduce_balanced(i128::from(a) * i128::from(b), i128::from(M))
}

pub(crate) unsafe extern "C" fn mul_mod_width(a: i64, b: i64, width: u8) -> i64 {
    reduce_balanced(i128::from(a) * i128::from(b), pow3_u32(u32::from(width)))
}

unsafe extern "C" fn shim_check_region_rw<H: JitHost>(
    ctx: *mut JitCtx,
    start: i64,
    len: i64,
    write: u8,
) -> u8 {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    u8::from(host.check_region_rw(start, len, write != 0))
}

unsafe extern "C" fn shim_read_checked<H: JitHost>(
    ctx: *mut JitCtx,
    addr: i64,
    width: u8,
    ok_out: *mut u8,
) -> i64 {
    // SAFETY: `ctx`, `host_ptr`, and `ok_out` are valid pointers created by caller/JIT frame.
    let (host, ok_ref) = unsafe { (&mut *((*ctx).host_ptr as *mut H), &mut *ok_out) };
    let mut ok = false;
    let val = host.read_checked(addr, width, &mut ok);
    *ok_ref = u8::from(ok);
    val
}

unsafe extern "C" fn shim_write_checked<H: JitHost>(
    ctx: *mut JitCtx,
    addr: i64,
    width: u8,
    val: i64,
) -> u8 {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    u8::from(host.write_checked(addr, width, val))
}

unsafe extern "C" fn shim_read_unchecked<H: JitHost>(
    ctx: *mut JitCtx,
    addr: i64,
    width: u8,
) -> i64 {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    host.read_unchecked(addr, width)
}

unsafe extern "C" fn shim_write_unchecked<H: JitHost>(
    ctx: *mut JitCtx,
    addr: i64,
    width: u8,
    val: i64,
) {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    host.write_unchecked(addr, width, val);
}

unsafe extern "C" fn shim_copy_small_checked<H: JitHost>(
    ctx: *mut JitCtx,
    dst: i64,
    src: i64,
    len: u8,
) -> u8 {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    u8::from(host.copy_small_checked(dst, src, len))
}

unsafe extern "C" fn shim_float_op<H: JitHost>(
    ctx: *mut JitCtx,
    op: u8,
    fmt_a: u8,
    fmt_b: u8,
    dst: i64,
    a: i64,
    b: i64,
    has_b: u8,
) -> u8 {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    u8::from(host.float_op(op, fmt_a, fmt_b, dst, a, b, has_b != 0))
}

unsafe extern "C" fn shim_fcmp_op<H: JitHost>(
    ctx: *mut JitCtx,
    fmt: u8,
    rel: i64,
    ord: i64,
    a: i64,
    b: i64,
) -> u8 {
    // SAFETY: `ctx` and `host_ptr` point to a live `H` for the duration of JIT execution.
    let host = unsafe { &mut *((*ctx).host_ptr as *mut H) };
    u8::from(host.fcmp_op(fmt, rel, ord, a, b))
}

pub(crate) const fn vtable_for<H: JitHost>() -> HostVtable {
    HostVtable {
        check_region_rw: shim_check_region_rw::<H>,
        read_checked: shim_read_checked::<H>,
        write_checked: shim_write_checked::<H>,
        read_unchecked: shim_read_unchecked::<H>,
        write_unchecked: shim_write_unchecked::<H>,
        copy_small_checked: shim_copy_small_checked::<H>,
        float_op: shim_float_op::<H>,
        fcmp_op: shim_fcmp_op::<H>,
        mul_mod_w27,
        mul_mod_width,
    }
}
