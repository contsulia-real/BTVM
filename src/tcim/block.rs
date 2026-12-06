//! Pre-decoded basic block cache for fast single-controller execution.

use crate::btf::FloatFormat;
use crate::core::{H, Width};
use crate::isa::{
    AddrDesc, DecodedInstruction, InstructionMode, Opcode, Operand, QtyDesc, TargetDesc,
    decode_instruction_into,
};
use crate::memory::{AccessKind, Memory, MemoryError};

const BLOCK_CACHE_SIZE: usize = 2048;
const MAX_BLOCK_OPS: usize = 32;

#[derive(Clone, Copy, Debug)]
pub(crate) enum FastAddr {
    Abs(i64),
    Fp(i64),
    IndAbs(i64),
    IndFp(i64),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FastOpKind {
    IntBin1 {
        op: Opcode,
        width: Width,
        dst: FastAddr,
        a: FastAddr,
        b: FastAddr,
    },
    IntUn1 {
        op: Opcode,
        width: Width,
        dst: FastAddr,
        a: FastAddr,
    },
    Rel1 {
        op: Opcode,
        width: Width,
        dst: FastAddr,
        a: FastAddr,
        b: FastAddr,
    },
    Fill1 {
        width: Width,
        dst: FastAddr,
        imm: i64,
    },
    CopySmall {
        dst: FastAddr,
        src: FastAddr,
        len: u8,
    },
    Not1 {
        dst: FastAddr,
        src: FastAddr,
    },
    TritBin1 {
        op: Opcode,
        dst: FastAddr,
        a: FastAddr,
        b: FastAddr,
    },
    FloatBin1 {
        op: Opcode,
        fmt: FloatFormat,
        dst: FastAddr,
        a: FastAddr,
        b: FastAddr,
    },
    FloatUn1 {
        op: Opcode,
        fmt: FloatFormat,
        dst: FastAddr,
        a: FastAddr,
    },
    Fcmp1 {
        fmt: FloatFormat,
        rel: FastAddr,
        ord: FastAddr,
        a: FastAddr,
        b: FastAddr,
    },
    Itof1 {
        fmt: FloatFormat,
        dst: FastAddr,
        src: FastAddr,
    },
    Ftoi1 {
        fmt: FloatFormat,
        dst: FastAddr,
        src: FastAddr,
    },
    Fcvt1 {
        from: FloatFormat,
        to: FloatFormat,
        dst: FastAddr,
        src: FastAddr,
    },
    Fclass1 {
        fmt: FloatFormat,
        dst: FastAddr,
        src: FastAddr,
    },
    GetFp {
        dst: FastAddr,
    },
    SetFp {
        frame: FastAddr,
    },
    Jmp {
        target: FastAddr,
    },
    Jal {
        dst: FastAddr,
        target: FastAddr,
    },
    Br3 {
        cond: FastAddr,
        targets: [FastAddr; 3],
    },
    Brs {
        width: Width,
        cond: FastAddr,
        targets: [FastAddr; 3],
    },
    BrCmp {
        width: Width,
        a: FastAddr,
        b: FastAddr,
        targets: [FastAddr; 3],
    },
    Nop,
    Halt,
    Fallback,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FastOp {
    pub pc: i64,
    pub next_pc: i64,
    pub opcode: Opcode,
    pub kind: FastOpKind,
}

#[derive(Clone, Default)]
pub(crate) struct DecodedBlock {
    pub entry_pc: i64,
    pub epoch: u64,
    pub ops: Vec<FastOp>,
}

pub(crate) struct BlockCache {
    entries: Box<[DecodedBlock; BLOCK_CACHE_SIZE]>,
}

impl Default for BlockCache {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockCache {
    pub(crate) fn new() -> Self {
        let boxed = vec![DecodedBlock::default(); BLOCK_CACHE_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("fixed block cache capacity"));
        Self { entries: boxed }
    }

    #[inline(always)]
    fn slot_index(pc: i64) -> usize {
        ((pc as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 53) as usize
    }

    #[inline]
    pub(crate) fn get_or_compile(&mut self, pc: i64, memory: &mut Memory) -> Option<&DecodedBlock> {
        let epoch = memory.code_epoch();
        let idx = Self::slot_index(pc);
        let hit = {
            let entry = &self.entries[idx];
            entry.epoch == epoch && entry.entry_pc == pc && !entry.ops.is_empty()
        };
        if hit {
            return Some(&self.entries[idx]);
        }
        Self::compile_into(&mut self.entries[idx], pc, epoch, memory)
    }

    #[cold]
    fn compile_into<'a>(
        entry: &'a mut DecodedBlock,
        pc: i64,
        epoch: u64,
        memory: &mut Memory,
    ) -> Option<&'a DecodedBlock> {
        entry.epoch = 0;
        entry.entry_pc = pc;
        entry.ops.clear();

        let mut cur_pc = pc;
        for _ in 0..MAX_BLOCK_OPS {
            let mut cursor = i128::from(cur_pc);
            let Ok(decoded) = decode_instruction_into(&mut |buf| {
                memory.check_range(cursor, buf.len() as i128, AccessKind::Exec)?;
                memory.read_trits_into_exclusive_unchecked(cursor as i64, buf);
                cursor += buf.len() as i128;
                Ok::<(), MemoryError>(())
            }) else {
                break;
            };

            let next_i128 = i128::from(cur_pc) + decoded.len as i128;
            let next_pc = (-i128::from(H)..=i128::from(H))
                .contains(&next_i128)
                .then_some(next_i128 as i64);
            let (kind, is_terminal) = lower_op(cur_pc, next_pc, &decoded);
            entry.ops.push(FastOp {
                pc: cur_pc,
                next_pc: next_pc.unwrap_or(cur_pc),
                opcode: decoded.opcode,
                kind,
            });
            if is_terminal {
                break;
            }
            cur_pc = next_pc.expect("non-terminal op requires valid next_pc");
        }

        if entry.ops.is_empty() {
            return None;
        }
        entry.epoch = epoch;
        Some(entry)
    }
}

fn resolve_addr(pc: i64, desc: AddrDesc) -> Option<FastAddr> {
    let rel = |off: i64| -> Option<i64> {
        let addr = i128::from(pc) + i128::from(off);
        (-i128::from(H)..=i128::from(H))
            .contains(&addr)
            .then_some(addr as i64)
    };
    Some(match desc {
        AddrDesc::Absolute27(v) => FastAddr::Abs(v),
        AddrDesc::Absolute9(v) => FastAddr::Abs(i64::from(v)),
        AddrDesc::FpRelative27(off) => FastAddr::Fp(off),
        AddrDesc::FpRelative9(off) => FastAddr::Fp(i64::from(off)),
        AddrDesc::PcRelative27(off) => FastAddr::Abs(rel(off)?),
        AddrDesc::PcRelative9(off) => FastAddr::Abs(rel(i64::from(off))?),
        AddrDesc::IndirectAbsolute27(p) => FastAddr::IndAbs(p),
        AddrDesc::IndirectAbsolute9(p) => FastAddr::IndAbs(i64::from(p)),
        AddrDesc::IndirectFpRelative27(off) => FastAddr::IndFp(off),
        AddrDesc::IndirectFpRelative9(off) => FastAddr::IndFp(i64::from(off)),
        AddrDesc::IndirectPcRelative27(off) => FastAddr::IndAbs(rel(off)?),
        AddrDesc::IndirectPcRelative9(off) => FastAddr::IndAbs(rel(i64::from(off))?),
    })
}

fn resolve_target(pc: i64, next_pc: Option<i64>, target: TargetDesc) -> Option<FastAddr> {
    match target {
        TargetDesc::Addr(desc) => resolve_addr(pc, desc),
        TargetDesc::Next => next_pc.map(FastAddr::Abs),
    }
}

fn imm_qty_one(qty: QtyDesc) -> bool {
    matches!(qty, QtyDesc::Imm9(1) | QtyDesc::Imm27(1))
}

fn small_imm_qty(qty: QtyDesc) -> Option<u8> {
    match qty {
        QtyDesc::Imm9(v) if (1..=255).contains(&v) => Some(v as u8),
        QtyDesc::Imm27(v) if (1..=255).contains(&v) => Some(v as u8),
        _ => None,
    }
}

fn lower_op(pc: i64, next_pc: Option<i64>, decoded: &DecodedInstruction) -> (FastOpKind, bool) {
    use InstructionMode::*;
    use Opcode::*;
    use Operand::{Addr, Immediate, Quantity, Target};

    let fb = (FastOpKind::Fallback, true);
    let opcode = decoded.opcode;
    let ops = decoded.operands();

    if opcode == HALT && ops.is_empty() {
        return (FastOpKind::Halt, true);
    }
    if opcode == JMP
        && let [Target(t)] = ops
    {
        return match resolve_target(pc, next_pc, *t) {
            Some(target) => (FastOpKind::Jmp { target }, true),
            None => fb,
        };
    }
    if matches!(opcode, BR3 | BRS | BRCMP) {
        return match (opcode, decoded.mode, ops) {
            (BR3, _, [Addr(c), Target(t0), Target(t1), Target(t2)]) => {
                let (Some(cond), Some(f0), Some(f1), Some(f2)) = (
                    resolve_addr(pc, *c),
                    resolve_target(pc, next_pc, *t0),
                    resolve_target(pc, next_pc, *t1),
                    resolve_target(pc, next_pc, *t2),
                ) else {
                    return fb;
                };
                (
                    FastOpKind::Br3 {
                        cond,
                        targets: [f0, f1, f2],
                    },
                    true,
                )
            }
            (BRS, Int(width), [Addr(c), Target(t0), Target(t1), Target(t2)]) => {
                let (Some(cond), Some(f0), Some(f1), Some(f2)) = (
                    resolve_addr(pc, *c),
                    resolve_target(pc, next_pc, *t0),
                    resolve_target(pc, next_pc, *t1),
                    resolve_target(pc, next_pc, *t2),
                ) else {
                    return fb;
                };
                (
                    FastOpKind::Brs {
                        width,
                        cond,
                        targets: [f0, f1, f2],
                    },
                    true,
                )
            }
            (BRCMP, Int(width), [Addr(a), Addr(b), Target(t0), Target(t1), Target(t2)]) => {
                let (Some(fa), Some(fb_addr), Some(f0), Some(f1), Some(f2)) = (
                    resolve_addr(pc, *a),
                    resolve_addr(pc, *b),
                    resolve_target(pc, next_pc, *t0),
                    resolve_target(pc, next_pc, *t1),
                    resolve_target(pc, next_pc, *t2),
                ) else {
                    return fb;
                };
                (
                    FastOpKind::BrCmp {
                        width,
                        a: fa,
                        b: fb_addr,
                        targets: [f0, f1, f2],
                    },
                    true,
                )
            }
            _ => fb,
        };
    }

    if next_pc.is_none() {
        return fb;
    }

    match (opcode, decoded.mode, ops) {
        (JAL, _, [Addr(dst), Target(t)]) => {
            let (Some(dst), Some(target)) =
                (resolve_addr(pc, *dst), resolve_target(pc, next_pc, *t))
            else {
                return fb;
            };
            (FastOpKind::Jal { dst, target }, true)
        }
        (NOP, _, []) => (FastOpKind::Nop, false),
        (GETFP, _, [Addr(dst)]) => match resolve_addr(pc, *dst) {
            Some(dst) => (FastOpKind::GetFp { dst }, false),
            None => fb,
        },
        (SETFP, _, [Addr(frame)]) => match resolve_addr(pc, *frame) {
            Some(frame) => (FastOpKind::SetFp { frame }, false),
            None => fb,
        },
        (ADD | SUB | MUL | DIV | REM, Int(width), [Addr(d), Addr(a), Addr(b), Quantity(q)])
            if imm_qty_one(*q) =>
        {
            let (Some(dst), Some(a), Some(b)) = (
                resolve_addr(pc, *d),
                resolve_addr(pc, *a),
                resolve_addr(pc, *b),
            ) else {
                return fb;
            };
            (
                FastOpKind::IntBin1 {
                    op: opcode,
                    width,
                    dst,
                    a,
                    b,
                },
                false,
            )
        }
        (NEG | ABS | SIGN, Int(width), [Addr(d), Addr(a), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(a)) = (resolve_addr(pc, *d), resolve_addr(pc, *a)) else {
                return fb;
            };
            (
                FastOpKind::IntUn1 {
                    op: opcode,
                    width,
                    dst,
                    a,
                },
                false,
            )
        }
        (CMP | EQ, Int(width), [Addr(d), Addr(a), Addr(b), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(a), Some(b)) = (
                resolve_addr(pc, *d),
                resolve_addr(pc, *a),
                resolve_addr(pc, *b),
            ) else {
                return fb;
            };
            (
                FastOpKind::Rel1 {
                    op: opcode,
                    width,
                    dst,
                    a,
                    b,
                },
                false,
            )
        }
        (FILL, Int(width), [Addr(d), Immediate(imm), Quantity(q)]) if imm_qty_one(*q) => {
            match resolve_addr(pc, *d) {
                Some(dst) => (
                    FastOpKind::Fill1 {
                        width,
                        dst,
                        imm: *imm,
                    },
                    false,
                ),
                None => fb,
            }
        }
        (COPY, _, [Addr(d), Addr(s), Quantity(q)]) => {
            let (Some(len), Some(dst), Some(src)) = (
                small_imm_qty(*q),
                resolve_addr(pc, *d),
                resolve_addr(pc, *s),
            ) else {
                return fb;
            };
            (FastOpKind::CopySmall { dst, src, len }, false)
        }
        (NOT, _, [Addr(d), Addr(s), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(src)) = (resolve_addr(pc, *d), resolve_addr(pc, *s)) else {
                return fb;
            };
            (FastOpKind::Not1 { dst, src }, false)
        }
        (AND | OR | XOR, _, [Addr(d), Addr(a), Addr(b), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(a), Some(b)) = (
                resolve_addr(pc, *d),
                resolve_addr(pc, *a),
                resolve_addr(pc, *b),
            ) else {
                return fb;
            };
            (
                FastOpKind::TritBin1 {
                    op: opcode,
                    dst,
                    a,
                    b,
                },
                false,
            )
        }
        (FADD | FSUB | FMUL | FDIV, Float(fmt), [Addr(d), Addr(a), Addr(b), Quantity(q)])
            if imm_qty_one(*q) =>
        {
            let (Some(dst), Some(a), Some(b)) = (
                resolve_addr(pc, *d),
                resolve_addr(pc, *a),
                resolve_addr(pc, *b),
            ) else {
                return fb;
            };
            (
                FastOpKind::FloatBin1 {
                    op: opcode,
                    fmt,
                    dst,
                    a,
                    b,
                },
                false,
            )
        }
        (FNEG | FABS | FSQRT, Float(fmt), [Addr(d), Addr(a), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(a)) = (resolve_addr(pc, *d), resolve_addr(pc, *a)) else {
                return fb;
            };
            (
                FastOpKind::FloatUn1 {
                    op: opcode,
                    fmt,
                    dst,
                    a,
                },
                false,
            )
        }
        (FCMP, Float(fmt), [Addr(rel), Addr(ord), Addr(a), Addr(b), Quantity(q)])
            if imm_qty_one(*q) =>
        {
            let (Some(rel), Some(ord), Some(a), Some(b)) = (
                resolve_addr(pc, *rel),
                resolve_addr(pc, *ord),
                resolve_addr(pc, *a),
                resolve_addr(pc, *b),
            ) else {
                return fb;
            };
            (
                FastOpKind::Fcmp1 {
                    fmt,
                    rel,
                    ord,
                    a,
                    b,
                },
                false,
            )
        }
        (ITOF, Float(fmt), [Addr(d), Addr(s), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(src)) = (resolve_addr(pc, *d), resolve_addr(pc, *s)) else {
                return fb;
            };
            (FastOpKind::Itof1 { fmt, dst, src }, false)
        }
        (FTOI, Float(fmt), [Addr(d), Addr(s), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(src)) = (resolve_addr(pc, *d), resolve_addr(pc, *s)) else {
                return fb;
            };
            (FastOpKind::Ftoi1 { fmt, dst, src }, false)
        }
        (FCVT, Float(from), [Addr(d), Addr(s), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(src)) = (resolve_addr(pc, *d), resolve_addr(pc, *s)) else {
                return fb;
            };
            let to = match from {
                FloatFormat::Float27 => FloatFormat::Float54,
                FloatFormat::Float54 => FloatFormat::Float27,
            };
            (FastOpKind::Fcvt1 { from, to, dst, src }, false)
        }
        (FCLASS, Float(fmt), [Addr(d), Addr(s), Quantity(q)]) if imm_qty_one(*q) => {
            let (Some(dst), Some(src)) = (resolve_addr(pc, *d), resolve_addr(pc, *s)) else {
                return fb;
            };
            (FastOpKind::Fclass1 { fmt, dst, src }, false)
        }
        _ => fb,
    }
}
