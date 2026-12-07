//! JIT region discovery and `FastOp` -> `JitOp` lowering.

use std::collections::{HashSet, VecDeque};

use btvm_jit::ir::{
    JitAddr, JitBinOp, JitBlock, JitOp, JitOpKind, JitRegion, JitRelOp, JitTritOp, JitUnOp,
    JitWidth,
};

use crate::btf::FloatFormat;
use crate::core::Width;
use crate::isa::Opcode;
use crate::memory::Memory;
use crate::tcim::{BlockCache, FastAddr, FastOp, FastOpKind};

const MAX_TIGHT_BLOCKS: usize = 16;
const MAX_TIGHT_OPS: usize = 128;
const MAX_CALL_BLOCKS: usize = 24;
const MAX_CALL_OPS: usize = 192;

fn cvt_addr(a: FastAddr) -> JitAddr {
    match a {
        FastAddr::Abs(v) => JitAddr::Abs(v),
        FastAddr::Fp(v) => JitAddr::Fp(v),
        FastAddr::IndAbs(v) => JitAddr::IndAbs(v),
        FastAddr::IndFp(v) => JitAddr::IndFp(v),
    }
}

fn cvt_width(w: Width) -> JitWidth {
    match w {
        Width::W1 => JitWidth::W1,
        Width::W3 => JitWidth::W3,
        Width::W9 => JitWidth::W9,
        Width::W27 => JitWidth::W27,
    }
}

fn cvt_fmt(f: FloatFormat) -> u8 {
    match f {
        FloatFormat::Float27 => 0,
        FloatFormat::Float54 => 1,
    }
}

fn cvt_op(op: FastOp) -> JitOp {
    let kind = match op.kind {
        FastOpKind::IntBin1 {
            op,
            width,
            dst,
            a,
            b,
        } => JitOpKind::IntBin1 {
            op: match op {
                Opcode::ADD => JitBinOp::Add,
                Opcode::SUB => JitBinOp::Sub,
                Opcode::MUL => JitBinOp::Mul,
                Opcode::DIV => JitBinOp::Div,
                Opcode::REM => JitBinOp::Rem,
                _ => unreachable!(),
            },
            width: cvt_width(width),
            dst: cvt_addr(dst),
            a: cvt_addr(a),
            b: cvt_addr(b),
        },
        FastOpKind::IntUn1 { op, width, dst, a } => JitOpKind::IntUn1 {
            op: match op {
                Opcode::NEG => JitUnOp::Neg,
                Opcode::ABS => JitUnOp::Abs,
                Opcode::SIGN => JitUnOp::Sign,
                _ => unreachable!(),
            },
            width: cvt_width(width),
            dst: cvt_addr(dst),
            a: cvt_addr(a),
        },
        FastOpKind::Rel1 {
            op,
            width,
            dst,
            a,
            b,
        } => JitOpKind::Rel1 {
            op: match op {
                Opcode::CMP => JitRelOp::Cmp,
                Opcode::EQ => JitRelOp::Eq,
                _ => unreachable!(),
            },
            width: cvt_width(width),
            dst: cvt_addr(dst),
            a: cvt_addr(a),
            b: cvt_addr(b),
        },
        FastOpKind::Fill1 { width, dst, imm } => JitOpKind::Fill1 {
            width: cvt_width(width),
            dst: cvt_addr(dst),
            imm,
        },
        FastOpKind::CopySmall { dst, src, len } => JitOpKind::CopySmall {
            dst: cvt_addr(dst),
            src: cvt_addr(src),
            len,
        },
        FastOpKind::Not1 { dst, src } => JitOpKind::Not1 {
            dst: cvt_addr(dst),
            src: cvt_addr(src),
        },
        FastOpKind::TritBin1 { op, dst, a, b } => JitOpKind::TritBin1 {
            op: match op {
                Opcode::AND => JitTritOp::And,
                Opcode::OR => JitTritOp::Or,
                Opcode::XOR => JitTritOp::Xor,
                _ => unreachable!(),
            },
            dst: cvt_addr(dst),
            a: cvt_addr(a),
            b: cvt_addr(b),
        },
        FastOpKind::FloatBin1 { op, fmt, dst, a, b } => JitOpKind::FloatOp {
            op: match op {
                Opcode::FADD => btvm_jit::ir::JitFloatOpCode::Fadd,
                Opcode::FSUB => btvm_jit::ir::JitFloatOpCode::Fsub,
                Opcode::FMUL => btvm_jit::ir::JitFloatOpCode::Fmul,
                Opcode::FDIV => btvm_jit::ir::JitFloatOpCode::Fdiv,
                _ => unreachable!(),
            },
            fmt_a: cvt_fmt(fmt),
            fmt_b: cvt_fmt(fmt),
            dst: cvt_addr(dst),
            a: cvt_addr(a),
            b: Some(cvt_addr(b)),
        },
        FastOpKind::FloatUn1 { op, fmt, dst, a } => JitOpKind::FloatOp {
            op: match op {
                Opcode::FNEG => btvm_jit::ir::JitFloatOpCode::Fneg,
                Opcode::FABS => btvm_jit::ir::JitFloatOpCode::Fabs,
                Opcode::FSQRT => btvm_jit::ir::JitFloatOpCode::Fsqrt,
                _ => unreachable!(),
            },
            fmt_a: cvt_fmt(fmt),
            fmt_b: cvt_fmt(fmt),
            dst: cvt_addr(dst),
            a: cvt_addr(a),
            b: None,
        },
        FastOpKind::Fcmp1 {
            fmt,
            rel,
            ord,
            a,
            b,
        } => JitOpKind::Fcmp1 {
            fmt: cvt_fmt(fmt),
            rel: cvt_addr(rel),
            ord: cvt_addr(ord),
            a: cvt_addr(a),
            b: cvt_addr(b),
        },
        FastOpKind::Itof1 { fmt, dst, src } => JitOpKind::FloatOp {
            op: btvm_jit::ir::JitFloatOpCode::Itof,
            fmt_a: cvt_fmt(fmt),
            fmt_b: cvt_fmt(fmt),
            dst: cvt_addr(dst),
            a: cvt_addr(src),
            b: None,
        },
        FastOpKind::Ftoi1 { fmt, dst, src } => JitOpKind::FloatOp {
            op: btvm_jit::ir::JitFloatOpCode::Ftoi,
            fmt_a: cvt_fmt(fmt),
            fmt_b: cvt_fmt(fmt),
            dst: cvt_addr(dst),
            a: cvt_addr(src),
            b: None,
        },
        FastOpKind::Fcvt1 { from, to, dst, src } => JitOpKind::FloatOp {
            op: btvm_jit::ir::JitFloatOpCode::Fcvt,
            fmt_a: cvt_fmt(from),
            fmt_b: cvt_fmt(to),
            dst: cvt_addr(dst),
            a: cvt_addr(src),
            b: None,
        },
        FastOpKind::Fclass1 { fmt, dst, src } => JitOpKind::FloatOp {
            op: btvm_jit::ir::JitFloatOpCode::Fclass,
            fmt_a: cvt_fmt(fmt),
            fmt_b: cvt_fmt(fmt),
            dst: cvt_addr(dst),
            a: cvt_addr(src),
            b: None,
        },
        FastOpKind::GetFp { dst } => JitOpKind::GetFp { dst: cvt_addr(dst) },
        FastOpKind::Jmp { target } => JitOpKind::Jmp {
            target: cvt_addr(target),
        },
        FastOpKind::Br3 { cond, targets } => JitOpKind::Br3 {
            cond: cvt_addr(cond),
            targets: targets.map(cvt_addr),
        },
        FastOpKind::Brs {
            width,
            cond,
            targets,
        } => JitOpKind::Brs {
            width: cvt_width(width),
            cond: cvt_addr(cond),
            targets: targets.map(cvt_addr),
        },
        FastOpKind::BrCmp {
            width,
            a,
            b,
            targets,
        } => JitOpKind::BrCmp {
            width: cvt_width(width),
            a: cvt_addr(a),
            b: cvt_addr(b),
            targets: targets.map(cvt_addr),
        },
        FastOpKind::Nop => JitOpKind::Nop,
        FastOpKind::Halt => JitOpKind::Halt,
        FastOpKind::SetFp { frame } => JitOpKind::SetFp {
            frame: cvt_addr(frame),
        },
        FastOpKind::Jal { dst, target } => JitOpKind::Jal {
            dst: cvt_addr(dst),
            target: cvt_addr(target),
        },
        FastOpKind::Fallback => JitOpKind::Fallback,
    };
    JitOp {
        pc: op.pc,
        next_pc: op.next_pc,
        kind,
    }
}

fn region_has_backedge(blocks: &[JitBlock], expand_calls: bool) -> bool {
    let has_back = |target_pc: i64, bb_idx: usize| -> bool {
        blocks
            .iter()
            .position(|b| b.entry_pc == target_pc)
            .is_some_and(|target_idx| target_idx <= bb_idx)
    };
    for (bb_idx, blk) in blocks.iter().enumerate() {
        let Some(last) = blk.ops.last() else {
            continue;
        };
        match last.kind {
            JitOpKind::Jmp {
                target: JitAddr::Abs(t),
            } => {
                if has_back(t, bb_idx) {
                    return true;
                }
            }
            JitOpKind::Br3 { targets, .. }
            | JitOpKind::Brs { targets, .. }
            | JitOpKind::BrCmp { targets, .. } => {
                for t in targets {
                    if let JitAddr::Abs(tpc) = t
                        && has_back(tpc, bb_idx)
                    {
                        return true;
                    }
                }
            }
            JitOpKind::Halt | JitOpKind::Fallback => {}
            JitOpKind::SetFp { .. } => {
                if expand_calls && has_back(last.next_pc, bb_idx) {
                    return true;
                }
            }
            JitOpKind::Jal { target, .. } => {
                if expand_calls {
                    if let JitAddr::Abs(t) = target
                        && has_back(t, bb_idx)
                    {
                        return true;
                    }
                    if has_back(last.next_pc, bb_idx) {
                        return true;
                    }
                }
            }
            _ => {
                if has_back(last.next_pc, bb_idx) {
                    return true;
                }
            }
        }
    }
    false
}

fn discover_region(
    entry_pc: i64,
    memory: &mut Memory,
    block_cache: &mut BlockCache,
    max_blocks: usize,
    max_ops: usize,
    expand_calls: bool,
) -> (Vec<JitBlock>, usize) {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut blocks = Vec::new();
    let mut total_ops = 0usize;

    visited.insert(entry_pc);
    queue.push_back(entry_pc);

    while let Some(bpc) = queue.pop_front() {
        if blocks.len() >= max_blocks || total_ops >= max_ops {
            break;
        }
        let Some(blk) = block_cache.get_or_compile(bpc, memory) else {
            continue;
        };
        let ops: Vec<JitOp> = blk.ops.iter().copied().map(cvt_op).collect();
        if ops.is_empty() {
            continue;
        }
        total_ops += ops.len();
        let last_kind = ops.last().unwrap().kind;
        let last_next = ops.last().unwrap().next_pc;

        let mut enqueue = |target_pc: i64| {
            if visited.len() < max_blocks && visited.insert(target_pc) {
                queue.push_back(target_pc);
            }
        };
        match last_kind {
            JitOpKind::Jmp {
                target: JitAddr::Abs(t),
            } => enqueue(t),
            JitOpKind::Br3 { targets, .. }
            | JitOpKind::Brs { targets, .. }
            | JitOpKind::BrCmp { targets, .. } => {
                for t in targets {
                    if let JitAddr::Abs(tpc) = t {
                        enqueue(tpc);
                    }
                }
            }
            JitOpKind::SetFp { .. } => {
                if expand_calls {
                    enqueue(last_next);
                }
            }
            JitOpKind::Jal { target, .. } => {
                if expand_calls {
                    if let JitAddr::Abs(tpc) = target {
                        enqueue(tpc);
                    }
                    enqueue(last_next);
                }
            }
            JitOpKind::Halt | JitOpKind::Fallback => {}
            _ => enqueue(last_next),
        }
        blocks.push(JitBlock { entry_pc: bpc, ops });
    }

    (blocks, total_ops)
}

pub(super) fn build_jit_region(
    entry_pc: i64,
    memory: &mut Memory,
    block_cache: &mut BlockCache,
    allow_acyclic: bool,
) -> Option<JitRegion> {
    let epoch = memory.code_epoch();

    // Pass 1: FP-stable tight loop without crossing `SetFp`/`Jal` call boundaries.
    let (tight_blocks, tight_ops) = discover_region(
        entry_pc,
        memory,
        block_cache,
        MAX_TIGHT_BLOCKS,
        MAX_TIGHT_OPS,
        false,
    );
    if !tight_blocks.is_empty() && tight_ops > 0 && region_has_backedge(&tight_blocks, false) {
        return Some(JitRegion {
            entry_pc,
            epoch,
            blocks: tight_blocks,
        });
    }

    // Pass 2: In-region leaf-call loop or hot acyclic callee function.
    let (blocks, total_ops) = discover_region(
        entry_pc,
        memory,
        block_cache,
        MAX_CALL_BLOCKS,
        MAX_CALL_OPS,
        true,
    );
    if blocks.is_empty() || total_ops == 0 {
        return None;
    }
    let acyclic_ok = allow_acyclic
        && total_ops >= 4
        && !matches!(blocks[0].ops[0].kind, JitOpKind::Fallback | JitOpKind::Halt);
    if !region_has_backedge(&blocks, true) && !acyclic_ok {
        return None;
    }
    Some(JitRegion {
        entry_pc,
        epoch,
        blocks,
    })
}
