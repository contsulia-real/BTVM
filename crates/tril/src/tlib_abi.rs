//! Deterministic 27-trit ABI fingerprinting and symbol tagging for `.tlib` libraries.

use btvm::core::H;

use crate::ast::{ParamMode, SelfParam};
use crate::mir::MirFunc;
use crate::types::{Type, TypeRegistry};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

pub const RUNTIME_SYS_BLK_ABI: i64 = 1_415_926_535;
pub const RUNTIME_WORD_ABI: i64 = 2_718_281_828;
pub const INIT_HOOK_ABI: i64 = 3_141_592_653;

struct AbiHasher(u64);

impl AbiHasher {
    fn new(domain: &str) -> Self {
        let mut h = Self(FNV_OFFSET);
        h.write_str(domain);
        h
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.write_bytes(&[v]);
    }

    fn write_bool(&mut self, b: bool) {
        self.write_u8(u8::from(b));
    }

    fn write_i64(&mut self, v: i64) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    fn finish_27t(self) -> i64 {
        let range = 2 * i128::from(H) + 1;
        let mapped = (i128::from(self.0) % range) as i64 - H;
        if mapped == 0 { 1 } else { mapped }
    }

    fn finish_u64(self) -> u64 {
        self.0
    }
}

fn hash_type(h: &mut AbiHasher, types: &TypeRegistry, ty: Type, visiting: &mut Vec<Type>) {
    if let Some(pos) = visiting.iter().position(|&t| t == ty) {
        h.write_u8(0xfe);
        h.write_u64(pos as u64);
        return;
    }
    match ty {
        Type::Trit => h.write_u8(1),
        Type::Bool => h.write_u8(2),
        Type::I3 => h.write_u8(3),
        Type::I9 => h.write_u8(4),
        Type::I27 => h.write_u8(5),
        Type::F27 => h.write_u8(6),
        Type::F54 => h.write_u8(7),
        Type::Unit => h.write_u8(8),
        Type::String => h.write_u8(9),
        Type::Ptr(pid) => {
            let p = &types.ptrs[pid.0];
            h.write_u8(10);
            h.write_bool(p.is_var);
            h.write_bool(p.nullable);
            hash_type(h, types, p.elem, visiting);
        }
        Type::Vec(vid) => {
            let v = &types.vecs[vid.0];
            h.write_u8(11);
            h.write_u64(u64::from(v.len));
            hash_type(h, types, v.elem, visiting);
        }
        Type::List(lid) => {
            let l = &types.lists[lid.0];
            h.write_u8(12);
            hash_type(h, types, l.elem, visiting);
        }
        Type::Slice(sid) => {
            let s = &types.slices[sid.0];
            h.write_u8(13);
            hash_type(h, types, s.elem, visiting);
        }
        Type::Struct(sid) => {
            visiting.push(ty);
            let s = &types.structs[sid.0];
            h.write_u8(14);
            h.write_bool(s.is_tuple);
            h.write_str(&s.name);
            h.write_u64(u64::from(s.width_trits));
            h.write_u64(s.fields.len() as u64);
            for f in &s.fields {
                h.write_bool(f.is_pub);
                if f.is_pub {
                    h.write_str(&f.name);
                }
                h.write_bool(f.is_var);
                h.write_u64(u64::from(f.offset_trits));
                h.write_u64(u64::from(f.width_trits));
                hash_type(h, types, f.ty, visiting);
            }
            visiting.pop();
        }
        Type::Enum(eid) => {
            visiting.push(ty);
            let e = &types.enums[eid.0];
            h.write_u8(15);
            h.write_str(&e.name);
            h.write_u64(u64::from(e.width_trits));
            h.write_u64(u64::from(e.payload_offset_trits));
            hash_type(h, types, e.tag_ty, visiting);
            h.write_u64(e.variants.len() as u64);
            for v in &e.variants {
                h.write_str(&v.name);
                h.write_i64(v.tag_value);
                h.write_u64(v.fields.len() as u64);
                for f in &v.fields {
                    h.write_str(&f.name);
                    h.write_u64(u64::from(f.offset_trits));
                    h.write_u64(u64::from(f.width_trits));
                    hash_type(h, types, f.ty, visiting);
                }
            }
            visiting.pop();
        }
        Type::IfaceView(iid, is_var) => {
            visiting.push(ty);
            let iface = &types.ifaces[iid.0];
            h.write_u8(16);
            h.write_bool(is_var);
            h.write_str(&iface.name);
            h.write_u64(iface.methods.len() as u64);
            for m in &iface.methods {
                h.write_bool(m.is_variadic);
                h.write_str(&m.name);
                h.write_u8(match m.self_mode {
                    None => 0,
                    Some(SelfParam::Val) => 1,
                    Some(SelfParam::Var) => 2,
                    Some(SelfParam::Move) => 3,
                });
                h.write_u64(m.params.len() as u64);
                for &(pm, pty) in &m.params {
                    h.write_u8(match pm {
                        ParamMode::Val => 0,
                        ParamMode::Var => 1,
                        ParamMode::Move => 2,
                    });
                    hash_type(h, types, pty, visiting);
                }
                hash_type(h, types, m.return_type, visiting);
            }
            visiting.pop();
        }
        Type::Func(fid, is_var) => {
            visiting.push(ty);
            let fdef = types.func_type_def(fid);
            h.write_u8(17);
            h.write_bool(is_var);
            h.write_u64(fdef.params.len() as u64);
            for &(pm, pty) in &fdef.params {
                h.write_u8(match pm {
                    ParamMode::Val => 0,
                    ParamMode::Var => 1,
                    ParamMode::Move => 2,
                });
                hash_type(h, types, pty, visiting);
            }
            hash_type(h, types, fdef.return_type, visiting);
            visiting.pop();
        }
    }
}

pub fn func_abi_fingerprint(
    types: &TypeRegistry,
    has_sret: bool,
    params: &[(Type, bool)],
    return_type: Type,
) -> i64 {
    let mut h = AbiHasher::new("tril-fn-v1");
    let mut visiting = Vec::new();
    h.write_bool(has_sret);
    hash_type(&mut h, types, return_type, &mut visiting);
    h.write_u64(params.len() as u64);
    for &(pty, is_indirect) in params {
        h.write_bool(is_indirect);
        hash_type(&mut h, types, pty, &mut visiting);
    }
    h.finish_27t()
}

pub fn mir_func_abi_fingerprint(types: &TypeRegistry, func: &MirFunc) -> i64 {
    let params: Vec<(Type, bool)> = func.params.iter().map(|p| (p.ty, p.is_indirect)).collect();
    func_abi_fingerprint(types, func.has_sret, &params, func.return_type)
}

pub fn global_abi_fingerprint(types: &TypeRegistry, ty: Type) -> i64 {
    let mut h = AbiHasher::new("tril-global-v1");
    let mut visiting = Vec::new();
    hash_type(&mut h, types, ty, &mut visiting);
    h.finish_27t()
}

pub fn compute_lib_tag(pkg_name: &str, seed: &str) -> String {
    let sanitized: String = pkg_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(16)
        .collect();
    let prefix = if sanitized.is_empty() {
        "lib".to_string()
    } else {
        sanitized
    };
    let mut h = AbiHasher::new("tril-lib-tag-v1");
    h.write_str(pkg_name);
    h.write_str(seed);
    format!("{prefix}_{:08x}", (h.finish_u64() & 0xffff_ffff) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_and_check_std_dyna_abi_constants() {
        let reg = TypeRegistry::new();
        let unit_0 = func_abi_fingerprint(&reg, false, &[], Type::Unit);
        let unit_1 = func_abi_fingerprint(&reg, false, &[(Type::I27, false)], Type::Unit);
        let i27_0 = func_abi_fingerprint(&reg, false, &[], Type::I27);
        let i27_1 = func_abi_fingerprint(&reg, false, &[(Type::I27, false)], Type::I27);
        let i27_2 = func_abi_fingerprint(
            &reg,
            false,
            &[(Type::I27, false), (Type::I27, false)],
            Type::I27,
        );
        let i27_3 = func_abi_fingerprint(
            &reg,
            false,
            &[(Type::I27, false), (Type::I27, false), (Type::I27, false)],
            Type::I27,
        );
        let dyna_src = include_str!("../std/dyna.tril").replace("\r\n", "\n");
        let mut expected_block = String::new();
        for (name, val) in [
            ("ABI_UNIT_0", unit_0),
            ("ABI_UNIT_1_I27", unit_1),
            ("ABI_I27_0", i27_0),
            ("ABI_I27_1", i27_1),
            ("ABI_I27_2", i27_2),
            ("ABI_I27_3", i27_3),
        ] {
            use std::fmt::Write;
            writeln!(expected_block, "pub val {name}: i27 = {val}").unwrap();
        }
        assert!(
            dyna_src.contains(&expected_block),
            "std/dyna.tril mismatch; expected block:\n{expected_block}"
        );
    }
}
