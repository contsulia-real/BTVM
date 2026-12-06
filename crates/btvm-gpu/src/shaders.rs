//! Portable WGSL compute shaders (core `u32`/`i32` arithmetic; zero `SHADER_INT64` requirement).

const I64_COMMON: &str = r#"
struct I64 {
    lo: u32,
    hi: i32,
}

const H_LO: u32 = 0xBC83BFDDu;
const H_HI: i32 = 0x00000377;
const M_LO: u32 = 0x79077FBBu;
const M_HI: i32 = 0x000006EF;

fn i64_zero() -> I64 {
    return I64(0u, 0);
}

fn i64_neg(a: I64) -> I64 {
    let lo = (~a.lo) + 1u;
    let carry = select(0, 1, lo == 0u);
    let hi = (~a.hi) + carry;
    return I64(lo, hi);
}

fn i64_abs(a: I64) -> I64 {
    if (a.hi < 0) {
        return i64_neg(a);
    }
    return a;
}

fn i64_add(a: I64, b: I64) -> I64 {
    let lo = a.lo + b.lo;
    let carry = select(0, 1, lo < a.lo);
    let hi = a.hi + b.hi + carry;
    return I64(lo, hi);
}

fn i64_sub(a: I64, b: I64) -> I64 {
    let lo = a.lo - b.lo;
    let borrow = select(0, 1, a.lo < b.lo);
    let hi = a.hi - b.hi - borrow;
    return I64(lo, hi);
}

fn i64_gt(a: I64, b: I64) -> bool {
    return (a.hi > b.hi) || (a.hi == b.hi && a.lo > b.lo);
}

fn i64_lt(a: I64, b: I64) -> bool {
    return (a.hi < b.hi) || (a.hi == b.hi && a.lo < b.lo);
}

fn wrap_balanced_w27(v: I64) -> I64 {
    let h = I64(H_LO, H_HI);
    let nh = i64_neg(h);
    let m = I64(M_LO, M_HI);
    if (i64_gt(v, h)) {
        return i64_sub(v, m);
    }
    if (i64_lt(v, nh)) {
        return i64_add(v, m);
    }
    return v;
}

fn mul32(x: u32, y: u32) -> vec2<u32> {
    let x0 = x & 0xFFFFu;
    let x1 = x >> 16u;
    let y0 = y & 0xFFFFu;
    let y1 = y >> 16u;
    let p00 = x0 * y0;
    let p01 = x0 * y1;
    let p10 = x1 * y0;
    let p11 = x1 * y1;
    let mid = (p00 >> 16u) + (p01 & 0xFFFFu) + (p10 & 0xFFFFu);
    let lo = (p00 & 0xFFFFu) | (mid << 16u);
    let hi = p11 + (p01 >> 16u) + (p10 >> 16u) + (mid >> 16u);
    return vec2<u32>(lo, hi);
}

fn mul64_u128(a: I64, b: I64) -> vec4<u32> {
    let a0 = a.lo;
    let a1 = u32(a.hi);
    let b0 = b.lo;
    let b1 = u32(b.hi);

    let m00 = mul32(a0, b0);
    let m01 = mul32(a0, b1);
    let m10 = mul32(a1, b0);
    let m11 = mul32(a1, b1);

    let w0 = m00.x;

    let s1a = m00.y + m01.x;
    let c1a = select(0u, 1u, s1a < m00.y);
    let w1 = s1a + m10.x;
    let c1b = select(0u, 1u, w1 < s1a);
    let c1 = c1a + c1b;

    let s2a = m01.y + m10.y;
    let c2a = select(0u, 1u, s2a < m01.y);
    let s2b = s2a + m11.x;
    let c2b = select(0u, 1u, s2b < s2a);
    let w2 = s2b + c1;
    let c2c = select(0u, 1u, w2 < s2b);
    let w3 = m11.y + c2a + c2b + c2c;

    return vec4<u32>(w0, w1, w2, w3);
}
"#;

pub(crate) fn add_w27_wgsl() -> String {
    format!(
        r#"{I64_COMMON}
@group(0) @binding(0) var<storage, read> a_buf: array<I64>;
@group(0) @binding(1) var<storage, read> b_buf: array<I64>;
@group(0) @binding(2) var<storage, read_write> out_buf: array<I64>;
@group(0) @binding(3) var<uniform> params: vec4<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let idx = gid.x;
    if (idx >= params.x) {{
        return;
    }}
    let s = i64_add(a_buf[idx], b_buf[idx]);
    out_buf[idx] = wrap_balanced_w27(s);
}}
"#
    )
}

pub(crate) fn sub_w27_wgsl() -> String {
    format!(
        r#"{I64_COMMON}
@group(0) @binding(0) var<storage, read> a_buf: array<I64>;
@group(0) @binding(1) var<storage, read> b_buf: array<I64>;
@group(0) @binding(2) var<storage, read_write> out_buf: array<I64>;
@group(0) @binding(3) var<uniform> params: vec4<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let idx = gid.x;
    if (idx >= params.x) {{
        return;
    }}
    let d = i64_sub(a_buf[idx], b_buf[idx]);
    out_buf[idx] = wrap_balanced_w27(d);
}}
"#
    )
}

pub(crate) fn mul_w27_wgsl() -> String {
    format!(
        r#"{I64_COMMON}
@group(0) @binding(0) var<storage, read> a_buf: array<I64>;
@group(0) @binding(1) var<storage, read> b_buf: array<I64>;
@group(0) @binding(2) var<storage, read_write> out_buf: array<I64>;
@group(0) @binding(3) var<uniform> params: vec4<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let idx = gid.x;
    if (idx >= params.x) {{
        return;
    }}
    let va = a_buf[idx];
    let vb = b_buf[idx];
    let neg = (va.hi < 0) != (vb.hi < 0);
    let ua = i64_abs(va);
    let ub = i64_abs(vb);
    let prod = mul64_u128(ua, ub);

    let m_hi_u = u32(M_HI);
    var r_lo = prod.z;
    var r_hi = 0u;

    // Since |va|, |vb| <= H < 2^42, prod < 2^84 so prod.z < 2^20 < M holds immediately.
    for (var shift: i32 = 63; shift >= 0; shift--) {{
        var bit = 0u;
        let s = u32(shift);
        if (s >= 32u) {{
            bit = (prod.y >> (s - 32u)) & 1u;
        }} else {{
            bit = (prod.x >> s) & 1u;
        }}
        let n_hi = (r_hi << 1u) | (r_lo >> 31u);
        let n_lo = (r_lo << 1u) | bit;
        if (n_hi > m_hi_u || (n_hi == m_hi_u && n_lo >= M_LO)) {{
            let slo = n_lo - M_LO;
            let br = select(0u, 1u, n_lo < M_LO);
            r_lo = slo;
            r_hi = n_hi - m_hi_u - br;
        }} else {{
            r_lo = n_lo;
            r_hi = n_hi;
        }}
    }}

    var rem = I64(r_lo, i32(r_hi));
    if (neg && (r_lo != 0u || r_hi != 0u)) {{
        rem = i64_neg(rem);
    }}
    out_buf[idx] = wrap_balanced_w27(rem);
}}
"#
    )
}

pub(crate) fn sum_w27_wgsl() -> String {
    format!(
        r#"{I64_COMMON}
@group(0) @binding(0) var<storage, read> a_buf: array<I64>;
@group(0) @binding(1) var<storage, read_write> out_buf: array<I64>;
@group(0) @binding(2) var<uniform> params: vec4<u32>;

var<workgroup> wg_sum: array<I64, 256>;

@compute @workgroup_size(256)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
) {{
    let idx = gid.x;
    let l = lid.x;
    var val = i64_zero();
    if (idx < params.x) {{
        val = a_buf[idx];
    }}
    wg_sum[l] = val;
    workgroupBarrier();

    var stride = 128u;
    while (stride > 0u) {{
        if (l < stride) {{
            wg_sum[l] = i64_add(wg_sum[l], wg_sum[l + stride]);
        }}
        workgroupBarrier();
        stride = stride >> 1u;
    }}
    if (l == 0u) {{
        out_buf[wid.x] = wg_sum[0];
    }}
}}
"#
    )
}

pub(crate) fn tdot_w27_wgsl() -> String {
    format!(
        r#"{I64_COMMON}
@group(0) @binding(0) var<storage, read> a_buf: array<I64>;
@group(0) @binding(1) var<storage, read> w_buf: array<u32>;
@group(0) @binding(2) var<storage, read_write> out_buf: array<I64>;
@group(0) @binding(3) var<uniform> params: vec4<u32>;

var<workgroup> wg_sum: array<I64, 256>;

@compute @workgroup_size(256)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
) {{
    let idx = gid.x;
    let l = lid.x;
    var val = i64_zero();
    if (idx < params.x) {{
        let packed = w_buf[idx >> 2u];
        let byte = (packed >> ((idx & 3u) * 8u)) & 0xFFu;
        if (byte == 1u) {{
            val = a_buf[idx];
        }} else if (byte == 0xFFu) {{
            val = i64_neg(a_buf[idx]);
        }}
    }}
    wg_sum[l] = val;
    workgroupBarrier();

    var stride = 128u;
    while (stride > 0u) {{
        if (l < stride) {{
            wg_sum[l] = i64_add(wg_sum[l], wg_sum[l + stride]);
        }}
        workgroupBarrier();
        stride = stride >> 1u;
    }}
    if (l == 0u) {{
        out_buf[wid.x] = wg_sum[0];
    }}
}}
"#
    )
}

pub(crate) fn dot_w27_wgsl() -> String {
    format!(
        r#"{I64_COMMON}
@group(0) @binding(0) var<storage, read> a_buf: array<I64>;
@group(0) @binding(1) var<storage, read> b_buf: array<I64>;
@group(0) @binding(2) var<storage, read_write> out_buf: array<vec4<u32>>;
@group(0) @binding(3) var<uniform> params: vec4<u32>;

var<workgroup> wg_sum: array<vec4<u32>, 256>;

fn u128_neg(v: vec4<u32>) -> vec4<u32> {{
    let x0 = ~v.x + 1u;
    let c0 = select(0u, 1u, x0 == 0u);
    let x1 = ~v.y + c0;
    let c1 = select(0u, 1u, c0 == 1u && x1 == 0u);
    let x2 = ~v.z + c1;
    let c2 = select(0u, 1u, c1 == 1u && x2 == 0u);
    let x3 = ~v.w + c2;
    return vec4<u32>(x0, x1, x2, x3);
}}

fn u128_add(a: vec4<u32>, b: vec4<u32>) -> vec4<u32> {{
    let w0 = a.x + b.x;
    let c0 = select(0u, 1u, w0 < a.x);

    let s1 = a.y + b.y;
    let c1a = select(0u, 1u, s1 < a.y);
    let w1 = s1 + c0;
    let c1b = select(0u, 1u, w1 < s1);
    let c1 = c1a + c1b;

    let s2 = a.z + b.z;
    let c2a = select(0u, 1u, s2 < a.z);
    let w2 = s2 + c1;
    let c2b = select(0u, 1u, w2 < s2);
    let c2 = c2a + c2b;

    let w3 = a.w + b.w + c2;
    return vec4<u32>(w0, w1, w2, w3);
}}

@compute @workgroup_size(256)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
) {{
    let idx = gid.x;
    let l = lid.x;
    var val = vec4<u32>(0u, 0u, 0u, 0u);
    if (idx < params.x) {{
        let va = a_buf[idx];
        let vb = b_buf[idx];
        let neg = (va.hi < 0) != (vb.hi < 0);
        let ua = i64_abs(va);
        let ub = i64_abs(vb);
        val = mul64_u128(ua, ub);
        if (neg) {{
            val = u128_neg(val);
        }}
    }}
    wg_sum[l] = val;
    workgroupBarrier();

    var stride = 128u;
    while (stride > 0u) {{
        if (l < stride) {{
            wg_sum[l] = u128_add(wg_sum[l], wg_sum[l + stride]);
        }}
        workgroupBarrier();
        stride = stride >> 1u;
    }}
    if (l == 0u) {{
        out_buf[wid.x] = wg_sum[0];
    }}
}}
"#
    )
}

pub(crate) fn lut3_wgsl() -> &'static str {
    r#"
struct LutUniform {
    count_words: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
    table: array<vec4<i32>, 8>,
}

@group(0) @binding(0) var<storage, read> a_buf: array<u32>;
@group(0) @binding(1) var<storage, read> b_buf: array<u32>;
@group(0) @binding(2) var<storage, read> c_buf: array<u32>;
@group(0) @binding(3) var<storage, read_write> out_buf: array<u32>;
@group(0) @binding(4) var<uniform> lut: LutUniform;

fn lut_lookup(idx: i32) -> u32 {
    let u = u32(idx) & 31u;
    let v = lut.table[u >> 2u][u & 3u];
    return u32(v) & 0xFFu;
}

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let widx = gid.x;
    if (widx >= lut.count_words) {
        return;
    }
    let wa = a_buf[widx];
    let wb = b_buf[widx];
    let wc = c_buf[widx];
    var res = 0u;
    for (var lane: u32 = 0u; lane < 4u; lane++) {
        let sh = lane * 8u;
        let ta = extractBits(i32(wa), sh, 8u);
        let tb = extractBits(i32(wb), sh, 8u);
        let tc = extractBits(i32(wc), sh, 8u);
        let t_idx = 9 * ta + 3 * tb + tc + 13;
        res |= (lut_lookup(t_idx) << sh);
    }
    out_buf[widx] = res;
}
"#
}

pub(crate) fn packed_not_wgsl() -> &'static str {
    r#"
@group(0) @binding(0) var<storage, read> in_buf: array<u32>;
@group(0) @binding(1) var<storage, read_write> out_buf: array<u32>;
@group(0) @binding(2) var<uniform> params: vec4<u32>;

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let widx = gid.x;
    if (widx >= params.x) {
        return;
    }
    let w = in_buf[widx];
    var res = 0u;
    for (var lane: u32 = 0u; lane < 4u; lane++) {
        let sh = lane * 8u;
        let b = (w >> sh) & 0xFFu;
        let nb = 242u - min(b, 242u);
        res |= (nb << sh);
    }
    out_buf[widx] = res;
}
"#
}

pub(crate) fn packed_logic_wgsl() -> &'static str {
    r#"
@group(0) @binding(0) var<storage, read> a_buf: array<u32>;
@group(0) @binding(1) var<storage, read> b_buf: array<u32>;
@group(0) @binding(2) var<storage, read_write> out_buf: array<u32>;
@group(0) @binding(3) var<uniform> params: vec4<u32>;

fn apply_byte(ba: u32, bb: u32, op: u32) -> u32 {
    var va = ba;
    var vb = bb;
    var acc = 0u;
    var mul = 1u;
    for (var d: u32 = 0u; d < 5u; d++) {
        let da = va % 3u;
        let db = vb % 3u;
        va = va / 3u;
        vb = vb / 3u;
        var out_d = 0u;
        if (op == 0u) {
            out_d = min(da, db);
        } else if (op == 1u) {
            out_d = max(da, db);
        } else {
            let ta = i32(da) - 1;
            let tb = i32(db) - 1;
            var s = ta + tb;
            if (s > 1) {
                s -= 3;
            } else if (s < -1) {
                s += 3;
            }
            out_d = u32(s + 1);
        }
        acc += out_d * mul;
        mul *= 3u;
    }
    return acc;
}

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let widx = gid.x;
    if (widx >= params.x) {
        return;
    }
    let wa = a_buf[widx];
    let wb = b_buf[widx];
    let op = params.y;
    var res = 0u;
    for (var lane: u32 = 0u; lane < 4u; lane++) {
        let sh = lane * 8u;
        let ba = (wa >> sh) & 0xFFu;
        let bb = (wb >> sh) & 0xFFu;
        res |= (apply_byte(ba, bb, op) << sh);
    }
    out_buf[widx] = res;
}
"#
}
