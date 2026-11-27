//! Emits readable BTVM TASM assembly from Place-based TCIM-MIR (P3-A1 scalar subset).

use std::collections::BTreeMap;
use std::fmt::Write;

use btvm::btf::DecodedFloat;
use btvm::core::{Trit, H};

use crate::ast::{BinaryOp, UnaryOp};
use crate::btf_lit::encode_btf_trits;
use crate::mir::*;
use crate::types::Type;

const STACK_BASE: i64 = -3_000_000;
const STACK_SIZE: i64 = 65_536;
const ROOT_FP: i64 = STACK_BASE + STACK_SIZE - 81;
const RO_BASE: i64 = -1_000_000;
const DATA_BASE: i64 = -2_000_000;

/// Reserved per-function codegen scratch slots placed directly below `func.locals_trits`:
/// `t_rel(1T)`, `t_ord(1T)`, `t_w27(27T)`, `t_copy27(27T)`.
const CODEGEN_SCRATCH_TRITS: i64 = 56;

pub fn emit_tasm(mir: &MirProgram) -> String {
    let mut emitter = Emitter {
        mir,
        code: String::new(),
        ro_floats: BTreeMap::new(),
        ro_labels: Vec::new(),
        label_counter: 0,
    };

    emitter.emit_crt0();
    for func in &mir.funcs {
        emitter.emit_func(func);
    }

    let mut out = String::new();
    writeln!(out, ".entry 0").unwrap();
    writeln!(out, ".segment code, 0, rx").unwrap();
    out.push_str(&emitter.code);

    if !emitter.ro_labels.is_empty() {
        writeln!(out, ".segment ro, {RO_BASE}, r").unwrap();
        for (label, trits) in &emitter.ro_labels {
            let s: String = trits
                .iter()
                .map(|&t| match t {
                    -1 => '-',
                    0 => '0',
                    1 => '+',
                    _ => unreachable!(),
                })
                .collect();
            writeln!(out, "{label}: .trits \"{s}\"").unwrap();
        }
    }

    writeln!(out, ".segment data, {DATA_BASE}, rw").unwrap();
    writeln!(out, "__exit_blk: .word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    for (i, g) in mir.globals.iter().enumerate() {
        writeln!(out, "__g_{i}_{}: .zero {}", g.name, g.ty.width_trits()).unwrap();
    }

    writeln!(out, ".segment stack, {STACK_BASE}, rw").unwrap();
    writeln!(out, ".reserve {STACK_SIZE}").unwrap();

    out
}

struct Emitter<'a> {
    mir: &'a MirProgram,
    code: String,
    ro_floats: BTreeMap<Vec<Trit>, String>,
    ro_labels: Vec<(String, Vec<Trit>)>,
    label_counter: usize,
}

impl<'a> Emitter<'a> {
    fn next_label(&mut self, prefix: &str) -> String {
        let id = self.label_counter;
        self.label_counter += 1;
        format!("__L_{prefix}_{id}")
    }

    fn intern_float(&mut self, val: DecodedFloat, ty: Type) -> String {
        let format = ty.float_format().expect("float type");
        let trits = encode_btf_trits(val, format);
        if let Some(existing) = self.ro_floats.get(&trits) {
            return existing.clone();
        }
        let label = format!("__ro_f_{}", self.ro_labels.len());
        self.ro_floats.insert(trits.clone(), label.clone());
        self.ro_labels.push((label.clone(), trits));
        label
    }

    fn emit_crt0(&mut self) {
        let neg_h = -H;
        writeln!(self.code, "__start:").unwrap();
        writeln!(self.code, "    FILL.27 [{ROOT_FP}], {neg_h}, 1").unwrap();
        writeln!(self.code, "    FILL.27 [{}], {neg_h}, 1", ROOT_FP + 27).unwrap();
        writeln!(self.code, "    SETFP [{ROOT_FP}]").unwrap();

        if !self.mir.globals.is_empty() {
            let init_fn = self
                .mir
                .funcs
                .iter()
                .find(|f| f.symbol == "__init_globals")
                .expect("__init_globals emitted when globals exist");
            let child_off = init_fn.io_size;
            writeln!(self.code, "    GETFP [FP-{}]", child_off - 27).unwrap();
            writeln!(self.code, "    SETFP [FP-{child_off}]").unwrap();
            writeln!(self.code, "    JAL [FP+0], __fn___init_globals").unwrap();
            writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
        }

        let main_fn = &self.mir.funcs[self.mir.main_id.0];
        let main_io = main_fn.io_size;
        writeln!(self.code, "    GETFP [FP-{}]", main_io - 27).unwrap();
        writeln!(self.code, "    SETFP [FP-{main_io}]").unwrap();
        writeln!(self.code, "    JAL [FP+0], __fn_{}", main_fn.symbol).unwrap();
        writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
        writeln!(
            self.code,
            "    COPY [__exit_blk+27], [FP-{}], 27",
            main_io - 54
        )
        .unwrap();
        writeln!(self.code, "    SYSCALL [__exit_blk], [__exit_blk]").unwrap();
        writeln!(self.code, "    HALT").unwrap();
    }

    fn place_addr(&self, func: &MirFunc, place: Place, delta: i64) -> String {
        match place.root {
            PlaceRoot::Local(id) => {
                let neg = func.locals[id.0].fp_neg_offset - delta;
                fp_offset(-neg)
            }
            PlaceRoot::Param(idx) => {
                let pos = func.params[idx].1 + delta;
                fp_offset(pos)
            }
            PlaceRoot::ReturnSlot => fp_offset(54 + delta),
            PlaceRoot::Global(idx) => {
                let name = &self.mir.globals[idx].name;
                if delta == 0 {
                    format!("[__g_{idx}_{name}]")
                } else {
                    format!("[__g_{idx}_{name}+{delta}]")
                }
            }
        }
    }

    fn scratch_rel(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 1))
    }

    fn scratch_ord(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 2))
    }

    fn scratch_w27(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 29))
    }

    fn scratch_w27_plus(&self, func: &MirFunc, delta: i64) -> String {
        fp_offset(-(func.locals_trits + 29 - delta))
    }

    fn emit_func(&mut self, func: &MirFunc) {
        writeln!(self.code, "__fn_{}:", func.symbol).unwrap();
        let frame_locals = func.locals_trits + CODEGEN_SCRATCH_TRITS;
        for (idx, bb) in func.blocks.iter().enumerate() {
            writeln!(self.code, "__fn_{}_bb{idx}:", func.symbol).unwrap();
            for stmt in &bb.stmts {
                self.emit_stmt(func, frame_locals, stmt);
            }
            self.emit_term(func, &bb.term);
        }
    }

    fn emit_stmt(&mut self, func: &MirFunc, frame_locals: i64, stmt: &MirStmt) {
        match stmt {
            MirStmt::ConstInt { dst, value } => {
                let w = dst.ty.width_trits();
                let addr = self.place_addr(func, *dst, 0);
                writeln!(self.code, "    FILL.{w} {addr}, {value}, 1").unwrap();
            }
            MirStmt::ConstTrit { dst, value } => {
                let addr = self.place_addr(func, *dst, 0);
                writeln!(self.code, "    FILL.1 {addr}, {value}, 1").unwrap();
            }
            MirStmt::ConstBool { dst, value } => {
                let v = if *value { 1 } else { -1 };
                let addr = self.place_addr(func, *dst, 0);
                writeln!(self.code, "    FILL.1 {addr}, {v}, 1").unwrap();
            }
            MirStmt::ConstFloat { dst, value } => {
                let w = dst.ty.width_trits();
                let addr = self.place_addr(func, *dst, 0);
                if *value == DecodedFloat::Zero {
                    writeln!(self.code, "    FILL.1 {addr}, 0, {w}").unwrap();
                } else {
                    let ro = self.intern_float(*value, dst.ty);
                    writeln!(self.code, "    COPY {addr}, [{ro}], {w}").unwrap();
                }
            }
            MirStmt::Copy { dst, src } | MirStmt::BoolToTrit { dst, src } => {
                if dst != src {
                    let w = dst.ty.width_trits();
                    let d = self.place_addr(func, *dst, 0);
                    let s = self.place_addr(func, *src, 0);
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
            MirStmt::WidenInt { dst, src } => {
                let from_w = i64::from(src.ty.width_trits());
                let to_w = i64::from(dst.ty.width_trits());
                let d0 = self.place_addr(func, *dst, 0);
                let s0 = self.place_addr(func, *src, 0);
                if dst != src {
                    writeln!(self.code, "    COPY {d0}, {s0}, {from_w}").unwrap();
                }
                let d_tail = self.place_addr(func, *dst, from_w);
                writeln!(self.code, "    FILL.1 {d_tail}, 0, {}", to_w - from_w).unwrap();
            }
            MirStmt::NarrowInt { dst, src } => {
                if dst != src {
                    let w = dst.ty.width_trits();
                    let d = self.place_addr(func, *dst, 0);
                    let s = self.place_addr(func, *src, 0);
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
            MirStmt::IntToFloat { dst, src } => {
                let suffix = dst.ty.width_trits();
                let d = self.place_addr(func, *dst, 0);
                let from_w = i64::from(src.ty.width_trits());
                if from_w == 27 {
                    let s = self.place_addr(func, *src, 0);
                    writeln!(self.code, "    ITOF.{suffix} {d}, {s}, 1").unwrap();
                } else {
                    let s0 = self.place_addr(func, *src, 0);
                    let w0 = self.scratch_w27(func);
                    let w_tail = self.scratch_w27_plus(func, from_w);
                    writeln!(self.code, "    COPY {w0}, {s0}, {from_w}").unwrap();
                    writeln!(self.code, "    FILL.1 {w_tail}, 0, {}", 27 - from_w).unwrap();
                    writeln!(self.code, "    ITOF.{suffix} {d}, {w0}, 1").unwrap();
                }
            }
            MirStmt::FloatToInt { dst, src } => {
                let f_suffix = src.ty.width_trits();
                let s = self.place_addr(func, *src, 0);
                let to_w = dst.ty.width_trits();
                if to_w == 27 {
                    let d = self.place_addr(func, *dst, 0);
                    writeln!(self.code, "    FTOI.{f_suffix} {d}, {s}, 1").unwrap();
                } else {
                    let w0 = self.scratch_w27(func);
                    let d = self.place_addr(func, *dst, 0);
                    writeln!(self.code, "    FTOI.{f_suffix} {w0}, {s}, 1").unwrap();
                    writeln!(self.code, "    COPY {d}, {w0}, {to_w}").unwrap();
                }
            }
            MirStmt::FloatCvt { dst, src } => {
                let d = self.place_addr(func, *dst, 0);
                let s = self.place_addr(func, *src, 0);
                let op = match (src.ty, dst.ty) {
                    (Type::F27, Type::F54) => "FCVT.27to54",
                    (Type::F54, Type::F27) => "FCVT.54to27",
                    _ => unreachable!("invalid float conversion"),
                };
                writeln!(self.code, "    {op} {d}, {s}, 1").unwrap();
            }
            MirStmt::Unary { dst, op, src } => {
                let d = self.place_addr(func, *dst, 0);
                let s = self.place_addr(func, *src, 0);
                match op {
                    UnaryOp::Neg => {
                        let w = src.ty.width_trits();
                        if src.ty.is_float() {
                            writeln!(self.code, "    FNEG.{w} {d}, {s}, 1").unwrap();
                        } else {
                            writeln!(self.code, "    NEG.{w} {d}, {s}, 1").unwrap();
                        }
                    }
                    UnaryOp::NotBool | UnaryOp::NotTrit => {
                        writeln!(self.code, "    NOT {d}, {s}, 1").unwrap();
                    }
                }
            }
            MirStmt::Binary { dst, op, lhs, rhs } => {
                self.emit_binary(func, *dst, *op, *lhs, *rhs);
            }
            MirStmt::Call {
                dst,
                func: callee_id,
                args,
            } => {
                let callee = &self.mir.funcs[callee_id.0];
                let child_fp_neg = frame_locals + callee.io_size;
                // 1. Store caller's FP into callee's `[child_FP + 27]` slot.
                writeln!(self.code, "    GETFP {}", fp_offset(-(child_fp_neg - 27))).unwrap();
                // 2. Copy evaluated arguments into `[child_FP + param_off]`.
                for (arg_place, (pty, p_off)) in args.iter().zip(&callee.params) {
                    let s = self.place_addr(func, *arg_place, 0);
                    let d = fp_offset(-(child_fp_neg - *p_off));
                    let w = pty.width_trits();
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
                // 3. Switch FP to child frame, JAL, then restore caller FP from `[[FP+27]]`.
                writeln!(self.code, "    SETFP {}", fp_offset(-child_fp_neg)).unwrap();
                writeln!(self.code, "    JAL [FP+0], __fn_{}", callee.symbol).unwrap();
                writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
                // 4. Copy return value from `[child_FP + 54]` to destination if needed.
                if let Some(d_place) = dst {
                    let d = self.place_addr(func, *d_place, 0);
                    let s = fp_offset(-(child_fp_neg - 54));
                    let w = callee.return_type.width_trits();
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
        }
    }

    fn emit_binary(&mut self, func: &MirFunc, dst: Place, op: BinaryOp, lhs: Place, rhs: Place) {
        let d = self.place_addr(func, dst, 0);
        let l = self.place_addr(func, lhs, 0);
        let r = self.place_addr(func, rhs, 0);
        let ty = lhs.ty;
        let w = ty.width_trits();

        match op {
            BinaryOp::Add => {
                let m = if ty.is_float() { "FADD" } else { "ADD" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Sub => {
                let m = if ty.is_float() { "FSUB" } else { "SUB" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Mul => {
                let m = if ty.is_float() { "FMUL" } else { "MUL" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Div => {
                let m = if ty.is_float() { "FDIV" } else { "DIV" };
                writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Mod => {
                writeln!(self.code, "    REM.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::TritAnd => writeln!(self.code, "    AND {d}, {l}, {r}, 1").unwrap(),
            BinaryOp::TritXor => writeln!(self.code, "    XOR {d}, {l}, {r}, 1").unwrap(),
            BinaryOp::TritOr => writeln!(self.code, "    OR {d}, {l}, {r}, 1").unwrap(),
            BinaryOp::Eq if !ty.is_float() => {
                writeln!(self.code, "    EQ.{w} {d}, {l}, {r}, 1").unwrap();
            }
            BinaryOp::Ne if !ty.is_float() => {
                writeln!(self.code, "    EQ.{w} {d}, {l}, {r}, 1").unwrap();
                writeln!(self.code, "    NOT {d}, {d}, 1").unwrap();
            }
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge if !ty.is_float() => {
                let t_rel = self.scratch_rel(func);
                writeln!(self.code, "    CMP.{w} {t_rel}, {l}, {r}, 1").unwrap();
                let (v_lt, v_eq, v_gt) = match op {
                    BinaryOp::Lt => (1, -1, -1),
                    BinaryOp::Le => (1, 1, -1),
                    BinaryOp::Gt => (-1, -1, 1),
                    BinaryOp::Ge => (-1, 1, 1),
                    _ => unreachable!(),
                };
                self.emit_3way_bool_assign(&t_rel, &d, v_lt, v_eq, v_gt);
            }
            BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::Eq
            | BinaryOp::Ne => {
                // Float comparisons handle NaN (Dord == -1) cleanly.
                let t_rel = self.scratch_rel(func);
                let t_ord = self.scratch_ord(func);
                writeln!(self.code, "    FCMP.{w} {t_rel}, {t_ord}, {l}, {r}, 1").unwrap();
                let unord_lbl = self.next_label("fcmp_unord");
                let ord_lbl = self.next_label("fcmp_ord");
                let done_lbl = self.next_label("fcmp_done");
                writeln!(
                    self.code,
                    "    BR3 {t_ord}, {unord_lbl}, {unord_lbl}, {ord_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{unord_lbl}:").unwrap();
                let v_unord = if op == BinaryOp::Ne { 1 } else { -1 };
                writeln!(self.code, "    FILL.1 {d}, {v_unord}, 1").unwrap();
                writeln!(self.code, "    JMP {done_lbl}").unwrap();
                writeln!(self.code, "{ord_lbl}:").unwrap();
                let (v_lt, v_eq, v_gt) = match op {
                    BinaryOp::Lt => (1, -1, -1),
                    BinaryOp::Le => (1, 1, -1),
                    BinaryOp::Gt => (-1, -1, 1),
                    BinaryOp::Ge => (-1, 1, 1),
                    BinaryOp::Eq => (-1, 1, -1),
                    BinaryOp::Ne => (1, -1, 1),
                    _ => unreachable!(),
                };
                self.emit_3way_bool_assign(&t_rel, &d, v_lt, v_eq, v_gt);
                writeln!(self.code, "{done_lbl}:").unwrap();
            }
            BinaryOp::BoolAnd | BinaryOp::BoolOr => {
                unreachable!("lowered to short-circuit branches in MIR")
            }
        }
    }

    fn emit_3way_bool_assign(&mut self, sel: &str, dst: &str, v_lt: i8, v_eq: i8, v_gt: i8) {
        let lt_lbl = self.next_label("cmp_lt");
        let eq_lbl = self.next_label("cmp_eq");
        let gt_lbl = self.next_label("cmp_gt");
        let done_lbl = self.next_label("cmp_done");
        writeln!(self.code, "    BR3 {sel}, {lt_lbl}, {eq_lbl}, {gt_lbl}").unwrap();
        writeln!(self.code, "{lt_lbl}:").unwrap();
        writeln!(self.code, "    FILL.1 {dst}, {v_lt}, 1").unwrap();
        writeln!(self.code, "    JMP {done_lbl}").unwrap();
        writeln!(self.code, "{eq_lbl}:").unwrap();
        writeln!(self.code, "    FILL.1 {dst}, {v_eq}, 1").unwrap();
        writeln!(self.code, "    JMP {done_lbl}").unwrap();
        writeln!(self.code, "{gt_lbl}:").unwrap();
        writeln!(self.code, "    FILL.1 {dst}, {v_gt}, 1").unwrap();
        writeln!(self.code, "{done_lbl}:").unwrap();
    }

    fn emit_term(&mut self, func: &MirFunc, term: &MirTerm) {
        match term {
            MirTerm::Goto(bb) => {
                writeln!(self.code, "    JMP __fn_{}_bb{}", func.symbol, bb.0).unwrap();
            }
            MirTerm::BranchBool {
                cond,
                true_bb,
                false_bb,
            } => {
                let c = self.place_addr(func, *cond, 0);
                let f_lbl = format!("__fn_{}_bb{}", func.symbol, false_bb.0);
                let t_lbl = format!("__fn_{}_bb{}", func.symbol, true_bb.0);
                writeln!(self.code, "    BR3 {c}, {f_lbl}, {f_lbl}, {t_lbl}").unwrap();
            }
            MirTerm::BranchTrit {
                scrutinee,
                neg_bb,
                zero_bb,
                pos_bb,
            } => {
                let s = self.place_addr(func, *scrutinee, 0);
                writeln!(
                    self.code,
                    "    BR3 {s}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, neg_bb.0, func.symbol, zero_bb.0, func.symbol, pos_bb.0
                )
                .unwrap();
            }
            MirTerm::Return => {
                writeln!(self.code, "    JMP [FP+0]").unwrap();
            }
        }
    }
}

fn fp_offset(offset: i64) -> String {
    if offset == 0 {
        "[FP+0]".to_string()
    } else if offset > 0 {
        format!("[FP+{offset}]")
    } else {
        format!("[FP{offset}]")
    }
}
