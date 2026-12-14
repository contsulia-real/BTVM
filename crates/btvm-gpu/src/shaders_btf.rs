//! Portable core-WGSL compute shaders for BTF `Float27` and `Float54` (`FADD`/`FSUB`/`FMUL`/`FDIV`/`FSQRT`).

const BTF_U256_COMMON: &str = r#"
struct GpuFloat {
    tag: u32,
    sign: i32,
    exp: i32,
    _pad: u32,
    mag: vec4<u32>,
}

// Scalar 8-limb representation avoids WGSL local `array<u32, 8>` l-value indexing,
// which FXC (DX12 SM 5.x) rejects inside dynamic-bound loops (error X3500/X3511).
struct U256 {
    w0: u32,
    w1: u32,
    w2: u32,
    w3: u32,
    w4: u32,
    w5: u32,
    w6: u32,
    w7: u32,
}

const TAG_ZERO: u32 = 0u;
const TAG_FINITE: u32 = 1u;
const TAG_INF: u32 = 2u;
const TAG_NAN: u32 = 3u;

fn u256_zero() -> U256 {
    return U256(0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
}

fn u256_one() -> U256 {
    return U256(1u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
}

fn u256_from_vec4(m: vec4<u32>) -> U256 {
    return U256(m.x, m.y, m.z, m.w, 0u, 0u, 0u, 0u);
}

fn u256_to_vec4(a: U256) -> vec4<u32> {
    return vec4<u32>(a.w0, a.w1, a.w2, a.w3);
}

fn u256_is_zero(a: U256) -> bool {
    return (a.w0 | a.w1 | a.w2 | a.w3 | a.w4 | a.w5 | a.w6 | a.w7) == 0u;
}

fn u256_get(a: U256, idx: u32) -> u32 {
    switch (idx) {
        case 0u: { return a.w0; }
        case 1u: { return a.w1; }
        case 2u: { return a.w2; }
        case 3u: { return a.w3; }
        case 4u: { return a.w4; }
        case 5u: { return a.w5; }
        case 6u: { return a.w6; }
        case 7u: { return a.w7; }
        default: { return 0u; }
    }
}

fn u256_cmp(a: U256, b: U256) -> i32 {
    if (a.w7 != b.w7) { return select(-1, 1, a.w7 > b.w7); }
    if (a.w6 != b.w6) { return select(-1, 1, a.w6 > b.w6); }
    if (a.w5 != b.w5) { return select(-1, 1, a.w5 > b.w5); }
    if (a.w4 != b.w4) { return select(-1, 1, a.w4 > b.w4); }
    if (a.w3 != b.w3) { return select(-1, 1, a.w3 > b.w3); }
    if (a.w2 != b.w2) { return select(-1, 1, a.w2 > b.w2); }
    if (a.w1 != b.w1) { return select(-1, 1, a.w1 > b.w1); }
    if (a.w0 != b.w0) { return select(-1, 1, a.w0 > b.w0); }
    return 0;
}

fn u256_bits(a: U256) -> u32 {
    if (a.w7 != 0u) { return 224u + (32u - countLeadingZeros(a.w7)); }
    if (a.w6 != 0u) { return 192u + (32u - countLeadingZeros(a.w6)); }
    if (a.w5 != 0u) { return 160u + (32u - countLeadingZeros(a.w5)); }
    if (a.w4 != 0u) { return 128u + (32u - countLeadingZeros(a.w4)); }
    if (a.w3 != 0u) { return 96u + (32u - countLeadingZeros(a.w3)); }
    if (a.w2 != 0u) { return 64u + (32u - countLeadingZeros(a.w2)); }
    if (a.w1 != 0u) { return 32u + (32u - countLeadingZeros(a.w1)); }
    if (a.w0 != 0u) { return 32u - countLeadingZeros(a.w0); }
    return 0u;
}

fn u256_shl1(a: U256) -> U256 {
    return U256(
        a.w0 << 1u,
        (a.w1 << 1u) | (a.w0 >> 31u),
        (a.w2 << 1u) | (a.w1 >> 31u),
        (a.w3 << 1u) | (a.w2 >> 31u),
        (a.w4 << 1u) | (a.w3 >> 31u),
        (a.w5 << 1u) | (a.w4 >> 31u),
        (a.w6 << 1u) | (a.w5 >> 31u),
        (a.w7 << 1u) | (a.w6 >> 31u),
    );
}

fn u256_shl2(a: U256) -> U256 {
    return U256(
        a.w0 << 2u,
        (a.w1 << 2u) | (a.w0 >> 30u),
        (a.w2 << 2u) | (a.w1 >> 30u),
        (a.w3 << 2u) | (a.w2 >> 30u),
        (a.w4 << 2u) | (a.w3 >> 30u),
        (a.w5 << 2u) | (a.w4 >> 30u),
        (a.w6 << 2u) | (a.w5 >> 30u),
        (a.w7 << 2u) | (a.w6 >> 30u),
    );
}

fn adc(a: u32, b: u32, carry: u32) -> vec2<u32> {
    let s1 = a + b;
    let c1 = select(0u, 1u, s1 < a);
    let s2 = s1 + carry;
    let c2 = select(0u, 1u, s2 < s1);
    return vec2<u32>(s2, c1 + c2);
}

fn u256_add(a: U256, b: U256) -> U256 {
    let r0 = adc(a.w0, b.w0, 0u);
    let r1 = adc(a.w1, b.w1, r0.y);
    let r2 = adc(a.w2, b.w2, r1.y);
    let r3 = adc(a.w3, b.w3, r2.y);
    let r4 = adc(a.w4, b.w4, r3.y);
    let r5 = adc(a.w5, b.w5, r4.y);
    let r6 = adc(a.w6, b.w6, r5.y);
    let r7 = a.w7 + b.w7 + r6.y;
    return U256(r0.x, r1.x, r2.x, r3.x, r4.x, r5.x, r6.x, r7);
}

fn u256_add_u32(a: U256, v: u32) -> U256 {
    let w0 = a.w0 + v;
    var c = select(0u, 1u, w0 < a.w0);
    let w1 = a.w1 + c;
    c = select(0u, 1u, w1 < a.w1);
    let w2 = a.w2 + c;
    c = select(0u, 1u, w2 < a.w2);
    let w3 = a.w3 + c;
    c = select(0u, 1u, w3 < a.w3);
    let w4 = a.w4 + c;
    c = select(0u, 1u, w4 < a.w4);
    let w5 = a.w5 + c;
    c = select(0u, 1u, w5 < a.w5);
    let w6 = a.w6 + c;
    c = select(0u, 1u, w6 < a.w6);
    let w7 = a.w7 + c;
    return U256(w0, w1, w2, w3, w4, w5, w6, w7);
}

fn sbb(a: u32, b: u32, borrow: u32) -> vec2<u32> {
    let d1 = a - b;
    let b1 = select(0u, 1u, a < b);
    let d2 = d1 - borrow;
    let b2 = select(0u, 1u, d1 < borrow);
    return vec2<u32>(d2, b1 + b2);
}

fn u256_sub(a: U256, b: U256) -> U256 {
    let r0 = sbb(a.w0, b.w0, 0u);
    let r1 = sbb(a.w1, b.w1, r0.y);
    let r2 = sbb(a.w2, b.w2, r1.y);
    let r3 = sbb(a.w3, b.w3, r2.y);
    let r4 = sbb(a.w4, b.w4, r3.y);
    let r5 = sbb(a.w5, b.w5, r4.y);
    let r6 = sbb(a.w6, b.w6, r5.y);
    let r7 = a.w7 - b.w7 - r6.y;
    return U256(r0.x, r1.x, r2.x, r3.x, r4.x, r5.x, r6.x, r7);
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

fn mul_step(a: u32, rhs: u32, carry: u32) -> vec2<u32> {
    let p = mul32(a, rhs);
    let lo = p.x + carry;
    let c1 = select(0u, 1u, lo < p.x);
    return vec2<u32>(lo, p.y + c1);
}

fn u256_mul_u32(a: U256, rhs: u32) -> U256 {
    let r0 = mul_step(a.w0, rhs, 0u);
    let r1 = mul_step(a.w1, rhs, r0.y);
    let r2 = mul_step(a.w2, rhs, r1.y);
    let r3 = mul_step(a.w3, rhs, r2.y);
    let r4 = mul_step(a.w4, rhs, r3.y);
    let r5 = mul_step(a.w5, rhs, r4.y);
    let r6 = mul_step(a.w6, rhs, r5.y);
    let r7 = mul_step(a.w7, rhs, r6.y);
    return U256(r0.x, r1.x, r2.x, r3.x, r4.x, r5.x, r6.x, r7.x);
}

fn u256_shl_words(m: U256, k: u32) -> U256 {
    switch (k) {
        case 0u: { return m; }
        case 1u: { return U256(0u, m.w0, m.w1, m.w2, m.w3, m.w4, m.w5, m.w6); }
        case 2u: { return U256(0u, 0u, m.w0, m.w1, m.w2, m.w3, m.w4, m.w5); }
        case 3u: { return U256(0u, 0u, 0u, m.w0, m.w1, m.w2, m.w3, m.w4); }
        case 4u: { return U256(0u, 0u, 0u, 0u, m.w0, m.w1, m.w2, m.w3); }
        case 5u: { return U256(0u, 0u, 0u, 0u, 0u, m.w0, m.w1, m.w2); }
        case 6u: { return U256(0u, 0u, 0u, 0u, 0u, 0u, m.w0, m.w1); }
        case 7u: { return U256(0u, 0u, 0u, 0u, 0u, 0u, 0u, m.w0); }
        default: { return u256_zero(); }
    }
}

fn u256_mul(a: U256, b: U256) -> U256 {
    var prod = u256_zero();
    for (var k = 0u; k < 8u; k++) {
        let wk = u256_get(b, k);
        if (wk != 0u) {
            prod = u256_add(prod, u256_shl_words(u256_mul_u32(a, wk), k));
        }
    }
    return prod;
}

fn div3_step(x: u32, rem: u32) -> vec2<u32> {
    let qx = x / 3u;
    let rx = x - qx * 3u;
    let s = rem + rx;
    let extra = select(0u, 1u, s >= 3u);
    return vec2<u32>(rem * 0x55555555u + qx + extra, s - extra * 3u);
}

fn u256_div3(a: U256) -> U256 {
    let d7 = div3_step(a.w7, 0u);
    let d6 = div3_step(a.w6, d7.y);
    let d5 = div3_step(a.w5, d6.y);
    let d4 = div3_step(a.w4, d5.y);
    let d3 = div3_step(a.w3, d4.y);
    let d2 = div3_step(a.w2, d3.y);
    let d1 = div3_step(a.w1, d2.y);
    let d0 = div3_step(a.w0, d1.y);
    return U256(d0.x, d1.x, d2.x, d3.x, d4.x, d5.x, d6.x, d7.x);
}

fn pow3_lo(k: u32) -> u32 {
    switch (k) {
        case 0u: { return 1u; }
        case 1u: { return 3u; }
        case 2u: { return 9u; }
        case 3u: { return 27u; }
        case 4u: { return 81u; }
        case 5u: { return 243u; }
        case 6u: { return 729u; }
        case 7u: { return 2187u; }
        case 8u: { return 6561u; }
        case 9u: { return 19683u; }
        case 10u: { return 59049u; }
        case 11u: { return 177147u; }
        case 12u: { return 531441u; }
        case 13u: { return 1594323u; }
        case 14u: { return 4782969u; }
        default: { return 14348907u; }
    }
}

fn pow3_hi(k: u32) -> U256 {
    switch (k) {
        case 0u: { return U256(0x00000001u, 0u, 0u, 0u, 0u, 0u, 0u, 0u); }
        case 1u: { return U256(0x0290D741u, 0u, 0u, 0u, 0u, 0u, 0u, 0u); }
        case 2u: { return U256(0xE21E3E81u, 0x0006954Fu, 0u, 0u, 0u, 0u, 0u, 0u); }
        case 3u: { return U256(0xFABC35C1u, 0x25C56DAFu, 0x000010E4u, 0u, 0u, 0u, 0u, 0u); }
        case 4u: { return U256(0x797EBD01u, 0x7932278Cu, 0x56D4AF8Fu, 0x0000002Bu, 0u, 0u, 0u, 0u); }
        case 5u: { return U256(0x9C79D441u, 0x3CEA5978u, 0x8B18A2BCu, 0x6F32F1EFu, 0u, 0u, 0u, 0u); }
        case 6u: { return U256(0xF2C17B81u, 0x8DB5FB39u, 0x04498179u, 0xFAF40AC5u, 0x011D500Bu, 0u, 0u, 0u); }
        case 7u: { return U256(0x9C69B2C1u, 0x95B08463u, 0x99E21834u, 0x45DD2EFBu, 0x055E7429u, 0x0002DC0Du, 0u, 0u); }
        case 8u: { return U256(0x8A867A01u, 0x80421481u, 0xFB7BE364u, 0xE4588F7Cu, 0x5A4D2EEFu, 0x48E690DAu, 0x00000756u, 0u); }
        default: { return U256(0xBF2BD141u, 0x9BF2F8D3u, 0x97F6CD90u, 0x0B42D367u, 0x06BD869Fu, 0x55B98F10u, 0xD34622F5u, 0x00000012u); }
    }
}

fn u256_pow3(n: u32) -> U256 {
    let hi = n >> 4u;
    let lo = n & 15u;
    if (hi <= 9u) {
        return u256_mul_u32(pow3_hi(hi), pow3_lo(lo));
    }
    return u256_mul_u32(u256_mul_u32(pow3_hi(9u), 43046721u), pow3_lo(n - 160u));
}

fn u256_log3(a: U256) -> i32 {
    let order = ((u256_bits(a) - 1u) * 646u) / 1024u;
    let cmp = u256_cmp(a, u256_pow3(order + 1u));
    return i32(order + select(0u, 1u, cmp >= 0));
}

fn fmt_precision(fmt: u32) -> u32 {
    return select(21u, 45u, fmt != 0u);
}

fn fmt_e_max(fmt: u32) -> i32 {
    return select(364, 9841, fmt != 0u);
}

fn fmt_e_min(fmt: u32) -> i32 {
    return -fmt_e_max(fmt) + 1;
}

fn fmt_max_mag(fmt: u32) -> U256 {
    if (fmt == 0u) {
        // (3^21 - 1)/2 = 5_230_176_601
        return U256(0x37BE2959u, 0x00000001u, 0u, 0u, 0u, 0u, 0u, 0u);
    }
    // (3^45 - 1)/2 = 1_477_156_353_275_416_849_321
    return U256(0x84A4ABA9u, 0x13A994FEu, 0x00000050u, 0u, 0u, 0u, 0u, 0u);
}

fn fmt_min_normal(fmt: u32) -> U256 {
    if (fmt == 0u) {
        // (3^20 - 1)/2 + 1 = 1_743_392_201
        return U256(0x67EA0DC9u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
    }
    // (3^44 - 1)/2 + 1 = 492_385_451_091_805_616_441
    return U256(0x818C3939u, 0xB13886FFu, 0x0000001Au, 0u, 0u, 0u, 0u, 0u);
}

fn make_zero() -> GpuFloat {
    return GpuFloat(TAG_ZERO, 0, 0, 0u, vec4<u32>(0u));
}

fn make_inf(sign: i32) -> GpuFloat {
    return GpuFloat(TAG_INF, sign, 0, 0u, vec4<u32>(0u));
}

fn make_nan() -> GpuFloat {
    return GpuFloat(TAG_NAN, 0, 0, 0u, vec4<u32>(0u));
}

fn finish_round(sign: i32, q: U256, exp: i32, fmt: u32, round_up: bool) -> GpuFloat {
    let max_m = fmt_max_mag(fmt);
    var mag = q;
    var out_exp = exp;
    if (u256_cmp(q, max_m) < 0) {
        if (round_up) {
            mag = u256_add_u32(q, 1u);
        }
    } else if (round_up) {
        mag = fmt_min_normal(fmt);
        out_exp += 1;
    } else {
        mag = max_m;
    }
    if (out_exp > fmt_e_max(fmt)) {
        return make_inf(sign);
    }
    if (u256_is_zero(mag)) {
        return make_zero();
    }
    return GpuFloat(TAG_FINITE, sign, out_exp, 0u, u256_to_vec4(mag));
}
"#;

pub(crate) fn btf_binop_wgsl() -> String {
    format!(
        r#"{BTF_U256_COMMON}
const OP_FADD: u32 = 0u;
const OP_FSUB: u32 = 1u;
const OP_FMUL: u32 = 2u;
const OP_FDIV: u32 = 3u;

@group(0) @binding(0) var<storage, read_write> out_buf: array<GpuFloat>;
@group(0) @binding(1) var<storage, read> rhs_buf: array<GpuFloat>;
@group(0) @binding(2) var<uniform> params: vec4<u32>;

fn u256_shr_word(a: U256, idx: u32, bs: u32) -> u32 {{
    if (idx >= 8u) {{ return 0u; }}
    var w = u256_get(a, idx) >> bs;
    if (bs > 0u && (idx + 1u) < 8u) {{
        w |= u256_get(a, idx + 1u) << (32u - bs);
    }}
    return w;
}}

fn u256_shr(a: U256, shift: u32) -> U256 {{
    if (shift == 0u) {{ return a; }}
    if (shift >= 256u) {{ return u256_zero(); }}
    let ws = shift >> 5u;
    let bs = shift & 31u;
    return U256(
        u256_shr_word(a, ws, bs),
        u256_shr_word(a, ws + 1u, bs),
        u256_shr_word(a, ws + 2u, bs),
        u256_shr_word(a, ws + 3u, bs),
        u256_shr_word(a, ws + 4u, bs),
        u256_shr_word(a, ws + 5u, bs),
        u256_shr_word(a, ws + 6u, bs),
        u256_shr_word(a, ws + 7u, bs),
    );
}}

struct DivRem {{
    q: U256,
    r: U256,
}}

fn u256_div_rem(num: U256, den: U256) -> DivRem {{
    if (u256_cmp(num, den) < 0) {{
        return DivRem(u256_zero(), num);
    }}
    if (den.w0 == 1u
        && (den.w1 | den.w2 | den.w3 | den.w4 | den.w5 | den.w6 | den.w7) == 0u)
    {{
        return DivRem(num, u256_zero());
    }}
    let nb = u256_bits(num);
    let db = u256_bits(den);
    let diff = nb - db;
    var q = u256_zero();
    var r = u256_shr(num, diff + 1u);
    for (var bit: i32 = i32(diff); bit >= 0; bit--) {{
        r = u256_shl1(r);
        let wi = u32(bit) >> 5u;
        let bi = u32(bit) & 31u;
        r.w0 |= (u256_get(num, wi) >> bi) & 1u;
        q = u256_shl1(q);
        if (u256_cmp(r, den) >= 0) {{
            r = u256_sub(r, den);
            q.w0 |= 1u;
        }}
    }}
    return DivRem(q, r);
}}

fn round_scaled(sign: i32, num_in: U256, den_in: U256, scale: i32, fmt: u32) -> GpuFloat {{
    if (u256_is_zero(num_in)) {{
        return make_zero();
    }}
    var num = num_in;
    var den = den_in;
    let log_diff = u256_log3(num) - u256_log3(den);
    let power = u256_pow3(u32(abs(log_diff)));
    var below_power = false;
    if (log_diff >= 0) {{
        below_power = u256_cmp(num, u256_mul(den, power)) < 0;
    }} else {{
        below_power = u256_cmp(u256_mul(num, power), den) < 0;
    }}
    let order = scale + log_diff - select(0, 1, below_power);
    if (order > fmt_e_max(fmt)) {{
        return make_inf(sign);
    }}
    let prec = i32(fmt_precision(fmt));
    if (order < fmt_e_min(fmt) - prec) {{
        return make_zero();
    }}
    var exp = max(order, fmt_e_min(fmt));
    let frac = prec - 1;
    let shift = scale - exp + frac;
    if (shift >= 0) {{
        num = u256_mul(num, u256_pow3(u32(shift)));
    }} else {{
        den = u256_mul(den, u256_pow3(u32(-shift)));
    }}
    let qr = u256_div_rem(num, den);
    var q = qr.q;
    let rem = qr.r;

    let max_m = fmt_max_mag(fmt);
    let max_plus_2 = u256_add_u32(max_m, 2u);
    var midpoint_factor = 1u;
    if (u256_cmp(q, max_plus_2) >= 0) {{
        q = u256_div3(q);
        exp += 1;
        midpoint_factor = 3u;
    }}
    if (exp > fmt_e_max(fmt)) {{
        return make_inf(sign);
    }}

    var midpoint = u256_shl1(u256_add_u32(max_m, 1u));
    if (u256_cmp(q, max_m) < 0) {{
        midpoint = u256_add_u32(u256_shl1(q), 1u);
    }}
    let mp_scaled = u256_mul_u32(midpoint, midpoint_factor);
    let two_q_orig = u256_shl1(qr.q);
    var round_up = false;
    if (u256_cmp(mp_scaled, two_q_orig) < 0) {{
        round_up = true;
    }} else {{
        let diff = u256_sub(mp_scaled, two_q_orig);
        let lhs = u256_shl1(rem);
        let rhs = u256_mul(den, diff);
        round_up = u256_cmp(lhs, rhs) > 0;
    }}
    return finish_round(sign, q, exp, fmt, round_up);
}}

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let idx = gid.x;
    if (idx >= params.x) {{ return; }}
    let a = out_buf[idx];
    var b = rhs_buf[idx];
    let op = params.y;
    let fmt = params.z;

    if (op == OP_FSUB && (b.tag == TAG_INF || b.tag == TAG_FINITE)) {{
        b.sign = -b.sign;
    }}

    var need_round = false;
    var res = make_nan();
    var r_sign = 0;
    var r_num = u256_zero();
    var r_den = u256_one();
    var r_scale = 0;

    if (op == OP_FADD || op == OP_FSUB) {{
        if (a.tag == TAG_NAN || b.tag == TAG_NAN) {{
            res = make_nan();
        }} else if (a.tag == TAG_INF && b.tag == TAG_INF && a.sign != b.sign) {{
            res = make_nan();
        }} else if (a.tag == TAG_INF) {{
            res = a;
        }} else if (b.tag == TAG_INF) {{
            res = b;
        }} else if (a.tag == TAG_ZERO) {{
            res = b;
        }} else if (b.tag == TAG_ZERO) {{
            res = a;
        }} else {{
            let gap = abs(a.exp - b.exp);
            let prec = i32(fmt_precision(fmt));
            if (gap > prec) {{
                if (a.exp > b.exp) {{ res = a; }} else {{ res = b; }}
            }} else {{
                var ma = u256_from_vec4(a.mag);
                var mb = u256_from_vec4(b.mag);
                if (a.exp > b.exp) {{
                    ma = u256_mul(ma, u256_pow3(u32(gap)));
                }} else if (b.exp > a.exp) {{
                    mb = u256_mul(mb, u256_pow3(u32(gap)));
                }}
                r_sign = a.sign;
                if (a.sign == b.sign) {{
                    r_num = u256_add(ma, mb);
                }} else if (u256_cmp(ma, mb) >= 0) {{
                    r_num = u256_sub(ma, mb);
                }} else {{
                    r_sign = b.sign;
                    r_num = u256_sub(mb, ma);
                }}
                r_scale = min(a.exp, b.exp) - (prec - 1);
                need_round = true;
            }}
        }}
    }} else if (op == OP_FMUL) {{
        if (a.tag == TAG_NAN || b.tag == TAG_NAN) {{
            res = make_nan();
        }} else if ((a.tag == TAG_ZERO && b.tag == TAG_INF) || (a.tag == TAG_INF && b.tag == TAG_ZERO)) {{
            res = make_nan();
        }} else if (a.tag == TAG_ZERO || b.tag == TAG_ZERO) {{
            res = make_zero();
        }} else if (a.tag == TAG_INF || b.tag == TAG_INF) {{
            res = make_inf(a.sign * b.sign);
        }} else {{
            let frac = i32(fmt_precision(fmt)) - 1;
            r_sign = a.sign * b.sign;
            r_num = u256_mul(u256_from_vec4(a.mag), u256_from_vec4(b.mag));
            r_scale = a.exp + b.exp - 2 * frac;
            need_round = true;
        }}
    }} else if (op == OP_FDIV) {{
        if (a.tag == TAG_NAN || b.tag == TAG_NAN) {{
            res = make_nan();
        }} else if ((a.tag == TAG_ZERO && b.tag == TAG_ZERO) || (a.tag == TAG_INF && b.tag == TAG_INF)) {{
            res = make_nan();
        }} else if (a.tag == TAG_ZERO || b.tag == TAG_INF) {{
            res = make_zero();
        }} else if (b.tag == TAG_ZERO) {{
            res = make_inf(a.sign);
        }} else if (a.tag == TAG_INF) {{
            res = make_inf(a.sign * b.sign);
        }} else {{
            r_sign = a.sign * b.sign;
            r_num = u256_from_vec4(a.mag);
            r_den = u256_from_vec4(b.mag);
            r_scale = a.exp - b.exp;
            need_round = true;
        }}
    }}

    if (need_round) {{
        res = round_scaled(r_sign, r_num, r_den, r_scale, fmt);
    }}
    out_buf[idx] = res;
}}
"#
    )
}

pub(crate) fn btf_fsqrt_wgsl() -> String {
    format!(
        r#"{BTF_U256_COMMON}
@group(0) @binding(0) var<storage, read_write> out_buf: array<GpuFloat>;
@group(0) @binding(1) var<uniform> params: vec4<u32>;

fn u256_isqrt(x: U256) -> U256 {{
    let bits = u256_bits(x);
    if (bits == 0u) {{ return u256_zero(); }}
    var q = u256_zero();
    var r = u256_zero();
    var pair: i32 = i32((bits - 1u) >> 1u);
    while (pair >= 0) {{
        let b_hi = u32(pair) * 2u + 1u;
        let b_lo = u32(pair) * 2u;
        let hi_bit = (u256_get(x, b_hi >> 5u) >> (b_hi & 31u)) & 1u;
        let lo_bit = (u256_get(x, b_lo >> 5u) >> (b_lo & 31u)) & 1u;
        r = u256_shl2(r);
        r.w0 |= (hi_bit << 1u) | lo_bit;
        let trial = u256_add_u32(u256_shl2(q), 1u);
        q = u256_shl1(q);
        if (u256_cmp(r, trial) >= 0) {{
            r = u256_sub(r, trial);
            q.w0 |= 1u;
        }}
        pair--;
    }}
    return q;
}}

fn div_euclid_2(x: i32) -> i32 {{
    return select(x / 2, (x - 1) / 2, x < 0 && (x & 1) != 0);
}}

fn btf_fsqrt(a: GpuFloat, fmt: u32) -> GpuFloat {{
    if (a.tag == TAG_ZERO || (a.tag == TAG_INF && a.sign == 1)) {{ return a; }}
    if (a.tag != TAG_FINITE || a.sign != 1) {{ return make_nan(); }}

    let mag = u256_from_vec4(a.mag);
    let frac = i32(fmt_precision(fmt)) - 1;
    let scale = a.exp - frac;
    var exp = div_euclid_2(u256_log3(mag) + scale);
    let shift = scale - 2 * (exp - frac);
    let radicand = u256_mul(mag, u256_pow3(u32(shift)));
    let root_orig = u256_isqrt(radicand);
    var q = root_orig;
    let max_m = fmt_max_mag(fmt);
    let max_plus_2 = u256_add_u32(max_m, 2u);
    var midpoint_factor = 1u;
    if (u256_cmp(q, max_plus_2) >= 0) {{
        q = u256_div3(q);
        exp += 1;
        midpoint_factor = 3u;
    }}
    if (exp > fmt_e_max(fmt)) {{
        return make_inf(1);
    }}
    var midpoint = u256_shl1(u256_add_u32(max_m, 1u));
    if (u256_cmp(q, max_m) < 0) {{
        midpoint = u256_add_u32(u256_shl1(q), 1u);
    }}
    let mp = u256_mul_u32(midpoint, midpoint_factor);
    let lhs = u256_shl2(radicand);
    let rhs = u256_mul(mp, mp);
    let round_up = u256_cmp(lhs, rhs) > 0;
    return finish_round(1, q, exp, fmt, round_up);
}}

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let idx = gid.x;
    if (idx >= params.x) {{ return; }}
    out_buf[idx] = btf_fsqrt(out_buf[idx], params.y);
}}
"#
    )
}
