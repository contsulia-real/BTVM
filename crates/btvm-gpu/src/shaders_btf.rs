//! Portable core-WGSL compute shaders for BTF `Float27` and `Float54` (`FADD`/`FSUB`/`FMUL`/`FDIV`/`FSQRT`).

pub(crate) fn btf_compute_wgsl() -> String {
    r#"
struct GpuFloat {
    tag: u32,
    sign: i32,
    exp: i32,
    _pad: u32,
    mag: vec4<u32>,
}

struct U256 {
    w: array<u32, 8>,
}

const TAG_ZERO: u32 = 0u;
const TAG_FINITE: u32 = 1u;
const TAG_INF: u32 = 2u;
const TAG_NAN: u32 = 3u;

const OP_FADD: u32 = 0u;
const OP_FSUB: u32 = 1u;
const OP_FMUL: u32 = 2u;
const OP_FDIV: u32 = 3u;
const OP_FSQRT: u32 = 4u;

@group(0) @binding(0) var<storage, read_write> out_buf: array<GpuFloat>;
@group(0) @binding(1) var<storage, read> rhs_buf: array<GpuFloat>;
@group(0) @binding(2) var<uniform> params: vec4<u32>;

fn u256_zero() -> U256 {
    return U256(array<u32, 8>(0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u));
}

fn u256_one() -> U256 {
    return U256(array<u32, 8>(1u, 0u, 0u, 0u, 0u, 0u, 0u, 0u));
}

fn u256_from_vec4(m: vec4<u32>) -> U256 {
    return U256(array<u32, 8>(m.x, m.y, m.z, m.w, 0u, 0u, 0u, 0u));
}

fn u256_to_vec4(a: U256) -> vec4<u32> {
    return vec4<u32>(a.w[0], a.w[1], a.w[2], a.w[3]);
}

fn u256_is_zero(a: U256) -> bool {
    return (a.w[0] | a.w[1] | a.w[2] | a.w[3] | a.w[4] | a.w[5] | a.w[6] | a.w[7]) == 0u;
}

fn u256_cmp(a: U256, b: U256) -> i32 {
    var va = a;
    var vb = b;
    for (var idx: i32 = 7; idx >= 0; idx--) {
        let i = u32(idx);
        if (va.w[i] > vb.w[i]) { return 1; }
        if (va.w[i] < vb.w[i]) { return -1; }
    }
    return 0;
}

fn u256_bits(a: U256) -> u32 {
    var va = a;
    for (var idx: i32 = 7; idx >= 0; idx--) {
        let word = va.w[u32(idx)];
        if (word != 0u) {
            return u32(idx) * 32u + (32u - countLeadingZeros(word));
        }
    }
    return 0u;
}

fn u256_shl1(a: U256) -> U256 {
    var va = a;
    var r = u256_zero();
    var carry = 0u;
    for (var i = 0u; i < 8u; i++) {
        let w = va.w[i];
        r.w[i] = (w << 1u) | carry;
        carry = w >> 31u;
    }
    return r;
}

fn u256_shl2(a: U256) -> U256 {
    var va = a;
    var r = u256_zero();
    var carry = 0u;
    for (var i = 0u; i < 8u; i++) {
        let w = va.w[i];
        r.w[i] = (w << 2u) | carry;
        carry = w >> 30u;
    }
    return r;
}

fn u256_shr(a: U256, shift: u32) -> U256 {
    if (shift == 0u) { return a; }
    if (shift >= 256u) { return u256_zero(); }
    var va = a;
    var r = u256_zero();
    let ws = shift >> 5u;
    let bs = shift & 31u;
    for (var i = 0u; i + ws < 8u; i++) {
        var w = va.w[i + ws] >> bs;
        if (bs > 0u && (i + ws + 1u) < 8u) {
            w |= va.w[i + ws + 1u] << (32u - bs);
        }
        r.w[i] = w;
    }
    return r;
}

fn u256_add(a: U256, b: U256) -> U256 {
    var va = a;
    var vb = b;
    var r = u256_zero();
    var carry = 0u;
    for (var i = 0u; i < 8u; i++) {
        let s1 = va.w[i] + vb.w[i];
        let c1 = select(0u, 1u, s1 < va.w[i]);
        let s2 = s1 + carry;
        let c2 = select(0u, 1u, s2 < s1);
        r.w[i] = s2;
        carry = c1 + c2;
    }
    return r;
}

fn u256_add_u32(a: U256, v: u32) -> U256 {
    var r = a;
    var carry = v;
    for (var i = 0u; i < 8u; i++) {
        let s = r.w[i] + carry;
        carry = select(0u, 1u, s < r.w[i]);
        r.w[i] = s;
        if (carry == 0u) { break; }
    }
    return r;
}

fn u256_sub(a: U256, b: U256) -> U256 {
    var va = a;
    var vb = b;
    var r = u256_zero();
    var borrow = 0u;
    for (var i = 0u; i < 8u; i++) {
        let d1 = va.w[i] - vb.w[i];
        let b1 = select(0u, 1u, va.w[i] < vb.w[i]);
        let d2 = d1 - borrow;
        let b2 = select(0u, 1u, d1 < borrow);
        r.w[i] = d2;
        borrow = b1 + b2;
    }
    return r;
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

fn u256_mul_u32(a: U256, rhs: u32) -> U256 {
    var va = a;
    var r = u256_zero();
    var carry = 0u;
    for (var i = 0u; i < 8u; i++) {
        let p = mul32(va.w[i], rhs);
        let lo = p.x + carry;
        let c1 = select(0u, 1u, lo < p.x);
        r.w[i] = lo;
        carry = p.y + c1;
    }
    return r;
}

fn u256_mul(a: U256, b: U256) -> U256 {
    var va = a;
    var vb = b;
    var prod = u256_zero();
    for (var i = 0u; i < 8u; i++) {
        if (va.w[i] == 0u) { continue; }
        var carry = 0u;
        for (var j = 0u; j < 8u - i; j++) {
            let p = mul32(va.w[i], vb.w[j]);
            let s1 = prod.w[i + j] + p.x;
            let c1 = select(0u, 1u, s1 < prod.w[i + j]);
            let s2 = s1 + carry;
            let c2 = select(0u, 1u, s2 < s1);
            prod.w[i + j] = s2;
            carry = p.y + c1 + c2;
        }
    }
    return prod;
}

struct DivRem {
    q: U256,
    r: U256,
}

fn u256_div_rem(num: U256, den: U256) -> DivRem {
    if (u256_cmp(num, den) < 0) {
        return DivRem(u256_zero(), num);
    }
    if (den.w[0] == 1u
        && (den.w[1] | den.w[2] | den.w[3] | den.w[4] | den.w[5] | den.w[6] | den.w[7]) == 0u)
    {
        return DivRem(num, u256_zero());
    }
    var vnum = num;
    let nb = u256_bits(vnum);
    let db = u256_bits(den);
    let diff = nb - db;
    var q = u256_zero();
    var r = u256_shr(vnum, diff + 1u);
    for (var bit: i32 = i32(diff); bit >= 0; bit--) {
        r = u256_shl1(r);
        let wi = u32(bit) >> 5u;
        let bi = u32(bit) & 31u;
        r.w[0] |= (vnum.w[wi] >> bi) & 1u;
        if (u256_cmp(r, den) >= 0) {
            r = u256_sub(r, den);
            q.w[wi] |= (1u << bi);
        }
    }
    return DivRem(q, r);
}

fn u256_isqrt(x: U256) -> U256 {
    var vx = x;
    let bits = u256_bits(vx);
    if (bits == 0u) { return u256_zero(); }
    var q = u256_zero();
    var r = u256_zero();
    var pair: i32 = i32((bits - 1u) >> 1u);
    while (pair >= 0) {
        let b_hi = u32(pair) * 2u + 1u;
        let b_lo = u32(pair) * 2u;
        let hi_bit = (vx.w[b_hi >> 5u] >> (b_hi & 31u)) & 1u;
        let lo_bit = (vx.w[b_lo >> 5u] >> (b_lo & 31u)) & 1u;
        r = u256_shl2(r);
        r.w[0] |= (hi_bit << 1u) | lo_bit;
        let trial = u256_add_u32(u256_shl2(q), 1u);
        q = u256_shl1(q);
        if (u256_cmp(r, trial) >= 0) {
            r = u256_sub(r, trial);
            q.w[0] |= 1u;
        }
        pair--;
    }
    return q;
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
        case 0u: { return U256(array<u32, 8>(0x00000001u, 0u, 0u, 0u, 0u, 0u, 0u, 0u)); }
        case 1u: { return U256(array<u32, 8>(0x0290D741u, 0u, 0u, 0u, 0u, 0u, 0u, 0u)); }
        case 2u: { return U256(array<u32, 8>(0xE21E3E81u, 0x0006954Fu, 0u, 0u, 0u, 0u, 0u, 0u)); }
        case 3u: { return U256(array<u32, 8>(0xFABC35C1u, 0x25C56DAFu, 0x000010E4u, 0u, 0u, 0u, 0u, 0u)); }
        case 4u: { return U256(array<u32, 8>(0x797EBD01u, 0x7932278Cu, 0x56D4AF8Fu, 0x0000002Bu, 0u, 0u, 0u, 0u)); }
        case 5u: { return U256(array<u32, 8>(0x9C79D441u, 0x3CEA5978u, 0x8B18A2BCu, 0x6F32F1EFu, 0u, 0u, 0u, 0u)); }
        case 6u: { return U256(array<u32, 8>(0xF2C17B81u, 0x8DB5FB39u, 0x04498179u, 0xFAF40AC5u, 0x011D500Bu, 0u, 0u, 0u)); }
        case 7u: { return U256(array<u32, 8>(0x9C69B2C1u, 0x95B08463u, 0x99E21834u, 0x45DD2EFBu, 0x055E7429u, 0x0002DC0Du, 0u, 0u)); }
        case 8u: { return U256(array<u32, 8>(0x8A867A01u, 0x80421481u, 0xFB7BE364u, 0xE4588F7Cu, 0x5A4D2EEFu, 0x48E690DAu, 0x00000756u, 0u)); }
        default: { return U256(array<u32, 8>(0xBF2BD141u, 0x9BF2F8D3u, 0x97F6CD90u, 0x0B42D367u, 0x06BD869Fu, 0x55B98F10u, 0xD34622F5u, 0x00000012u)); }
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
        return U256(array<u32, 8>(0x37BE2959u, 0x00000001u, 0u, 0u, 0u, 0u, 0u, 0u));
    }
    // (3^45 - 1)/2 = 1_477_156_353_275_416_849_321
    return U256(array<u32, 8>(0x84A4ABA9u, 0x13A994FEu, 0x00000050u, 0u, 0u, 0u, 0u, 0u));
}

fn fmt_min_normal(fmt: u32) -> U256 {
    if (fmt == 0u) {
        // (3^20 - 1)/2 + 1 = 1_743_392_201
        return U256(array<u32, 8>(0x67EA0DC9u, 0u, 0u, 0u, 0u, 0u, 0u, 0u));
    }
    // (3^44 - 1)/2 + 1 = 492_385_451_091_805_616_441
    return U256(array<u32, 8>(0x818C3939u, 0xB13886FFu, 0x0000001Au, 0u, 0u, 0u, 0u, 0u));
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

fn round_scaled(sign: i32, num_in: U256, den_in: U256, scale: i32, fmt: u32) -> GpuFloat {
    if (u256_is_zero(num_in)) {
        return make_zero();
    }
    var num = num_in;
    var den = den_in;
    let log_diff = u256_log3(num) - u256_log3(den);
    let power = u256_pow3(u32(abs(log_diff)));
    var below_power = false;
    if (log_diff >= 0) {
        below_power = u256_cmp(num, u256_mul(den, power)) < 0;
    } else {
        below_power = u256_cmp(u256_mul(num, power), den) < 0;
    }
    let order = scale + log_diff - select(0, 1, below_power);
    if (order > fmt_e_max(fmt)) {
        return make_inf(sign);
    }
    let prec = i32(fmt_precision(fmt));
    if (order < fmt_e_min(fmt) - prec) {
        return make_zero();
    }
    var exp = max(order, fmt_e_min(fmt));
    let frac = prec - 1;
    let shift = scale - exp + frac;
    if (shift >= 0) {
        num = u256_mul(num, u256_pow3(u32(shift)));
    } else {
        den = u256_mul(den, u256_pow3(u32(-shift)));
    }
    let qr = u256_div_rem(num, den);
    var q = qr.q;
    let rem = qr.r;

    let max_m = fmt_max_mag(fmt);
    let max_plus_2 = u256_add_u32(max_m, 2u);
    var midpoint_factor = 1u;
    if (u256_cmp(q, max_plus_2) >= 0) {
        q = u256_div_rem(q, U256(array<u32, 8>(3u, 0u, 0u, 0u, 0u, 0u, 0u, 0u))).q;
        exp += 1;
        midpoint_factor = 3u;
    }
    if (exp > fmt_e_max(fmt)) {
        return make_inf(sign);
    }

    var midpoint = u256_shl1(u256_add_u32(max_m, 1u));
    if (u256_cmp(q, max_m) < 0) {
        midpoint = u256_add_u32(u256_shl1(q), 1u);
    }
    let mp_scaled = u256_mul_u32(midpoint, midpoint_factor);
    let two_q_orig = u256_shl1(qr.q);
    var round_up = false;
    if (u256_cmp(mp_scaled, two_q_orig) < 0) {
        round_up = true;
    } else {
        let diff = u256_sub(mp_scaled, two_q_orig);
        let lhs = u256_shl1(rem);
        let rhs = u256_mul(den, diff);
        round_up = u256_cmp(lhs, rhs) > 0;
    }
    return finish_round(sign, q, exp, fmt, round_up);
}

fn btf_fneg(a: GpuFloat) -> GpuFloat {
    if (a.tag == TAG_INF || a.tag == TAG_FINITE) {
        return GpuFloat(a.tag, -a.sign, a.exp, 0u, a.mag);
    }
    return a;
}

fn btf_fadd(a: GpuFloat, b: GpuFloat, fmt: u32) -> GpuFloat {
    if (a.tag == TAG_NAN || b.tag == TAG_NAN) { return make_nan(); }
    if (a.tag == TAG_INF && b.tag == TAG_INF && a.sign != b.sign) { return make_nan(); }
    if (a.tag == TAG_INF) { return a; }
    if (b.tag == TAG_INF) { return b; }
    if (a.tag == TAG_ZERO) { return b; }
    if (b.tag == TAG_ZERO) { return a; }

    let gap = abs(a.exp - b.exp);
    let prec = i32(fmt_precision(fmt));
    if (gap > prec) {
        if (a.exp > b.exp) { return a; }
        return b;
    }
    var ma = u256_from_vec4(a.mag);
    var mb = u256_from_vec4(b.mag);
    if (a.exp > b.exp) {
        ma = u256_mul(ma, u256_pow3(u32(gap)));
    } else if (b.exp > a.exp) {
        mb = u256_mul(mb, u256_pow3(u32(gap)));
    }
    var sign = a.sign;
    var mag = u256_zero();
    if (a.sign == b.sign) {
        mag = u256_add(ma, mb);
    } else if (u256_cmp(ma, mb) >= 0) {
        mag = u256_sub(ma, mb);
    } else {
        sign = b.sign;
        mag = u256_sub(mb, ma);
    }
    return round_scaled(sign, mag, u256_one(), min(a.exp, b.exp) - (prec - 1), fmt);
}

fn btf_fmul(a: GpuFloat, b: GpuFloat, fmt: u32) -> GpuFloat {
    if (a.tag == TAG_NAN || b.tag == TAG_NAN) { return make_nan(); }
    if ((a.tag == TAG_ZERO && b.tag == TAG_INF) || (a.tag == TAG_INF && b.tag == TAG_ZERO)) {
        return make_nan();
    }
    if (a.tag == TAG_ZERO || b.tag == TAG_ZERO) { return make_zero(); }
    if (a.tag == TAG_INF || b.tag == TAG_INF) { return make_inf(a.sign * b.sign); }
    let frac = i32(fmt_precision(fmt)) - 1;
    let prod = u256_mul(u256_from_vec4(a.mag), u256_from_vec4(b.mag));
    return round_scaled(a.sign * b.sign, prod, u256_one(), a.exp + b.exp - 2 * frac, fmt);
}

fn btf_fdiv(a: GpuFloat, b: GpuFloat, fmt: u32) -> GpuFloat {
    if (a.tag == TAG_NAN || b.tag == TAG_NAN) { return make_nan(); }
    if ((a.tag == TAG_ZERO && b.tag == TAG_ZERO) || (a.tag == TAG_INF && b.tag == TAG_INF)) {
        return make_nan();
    }
    if (a.tag == TAG_ZERO || b.tag == TAG_INF) { return make_zero(); }
    if (b.tag == TAG_ZERO) { return make_inf(a.sign); }
    if (a.tag == TAG_INF) { return make_inf(a.sign * b.sign); }
    return round_scaled(a.sign * b.sign, u256_from_vec4(a.mag), u256_from_vec4(b.mag), a.exp - b.exp, fmt);
}

fn div_euclid_2(x: i32) -> i32 {
    return select(x / 2, (x - 1) / 2, x < 0 && (x & 1) != 0);
}

fn btf_fsqrt(a: GpuFloat, fmt: u32) -> GpuFloat {
    if (a.tag == TAG_ZERO || (a.tag == TAG_INF && a.sign == 1)) { return a; }
    if (a.tag != TAG_FINITE || a.sign != 1) { return make_nan(); }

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
    if (u256_cmp(q, max_plus_2) >= 0) {
        q = u256_div_rem(q, U256(array<u32, 8>(3u, 0u, 0u, 0u, 0u, 0u, 0u, 0u))).q;
        exp += 1;
        midpoint_factor = 3u;
    }
    if (exp > fmt_e_max(fmt)) {
        return make_inf(1);
    }
    var midpoint = u256_shl1(u256_add_u32(max_m, 1u));
    if (u256_cmp(q, max_m) < 0) {
        midpoint = u256_add_u32(u256_shl1(q), 1u);
    }
    let mp = u256_mul_u32(midpoint, midpoint_factor);
    let lhs = u256_shl2(radicand);
    let rhs = u256_mul(mp, mp);
    let round_up = u256_cmp(lhs, rhs) > 0;
    return finish_round(1, q, exp, fmt, round_up);
}

@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = gid.x;
    if (idx >= params.x) { return; }
    let a = out_buf[idx];
    let op = params.y;
    let fmt = params.z;
    var res = a;
    if (op == OP_FADD) {
        res = btf_fadd(a, rhs_buf[idx], fmt);
    } else if (op == OP_FSUB) {
        res = btf_fadd(a, btf_fneg(rhs_buf[idx]), fmt);
    } else if (op == OP_FMUL) {
        res = btf_fmul(a, rhs_buf[idx], fmt);
    } else if (op == OP_FDIV) {
        res = btf_fdiv(a, rhs_buf[idx], fmt);
    } else if (op == OP_FSQRT) {
        res = btf_fsqrt(a, fmt);
    }
    out_buf[idx] = res;
}
"#.to_string()
}
