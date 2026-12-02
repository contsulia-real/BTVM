//! Emits readable BTVM TASM assembly from Place-based TCIM-MIR (P3-A2).

use std::collections::BTreeMap;
use std::fmt::Write;

use btvm::btf::DecodedFloat;
use btvm::core::{Trit, H};

use crate::ast::{BinaryOp, UnaryOp};
use crate::btf_lit::encode_btf_trits;
use crate::mir::*;
use crate::types::Type;

const GUARD_TRITS: i64 = 4_096;
const MAIN_STACK_TRITS: i64 = 262_144;
const TOTAL_STACK_TRITS: i64 = GUARD_TRITS + MAIN_STACK_TRITS;
const SEG_GAP_TRITS: i64 = 4_096;

/// Reserved per-function codegen scratch slots placed directly below `func.locals_trits`:
/// `t_rel(1T)`, `t_ord(1T)`, `t_w27(27T)`, `t_const(27T)`, `t_addr0..4(5 * 27T)`, `t_loop(27T)`.
const CODEGEN_SCRATCH_TRITS: i64 = 218;

pub fn emit_tasm(mir: &MirProgram) -> String {
    let mut emitter = Emitter {
        mir,
        code: String::new(),
        ro_floats: BTreeMap::new(),
        ro_strings: BTreeMap::new(),
        ro_labels: Vec::new(),
        label_counter: 0,
    };

    emitter.emit_crt0();
    for func in &mir.funcs {
        emitter.emit_func(func);
    }

    let ro_trits_len: i64 = emitter
        .ro_labels
        .iter()
        .map(|(_, trits)| i64::try_from(trits.len()).unwrap())
        .sum();
    let vtable_trits_len: i64 = mir
        .vtables
        .iter()
        .map(|vt| i64::try_from(vt.methods.len() * 27).unwrap())
        .sum();
    let ro_size_trits = ro_trits_len + vtable_trits_len;
    let globals_size_trits: i64 = mir
        .globals
        .iter()
        .map(|g| i64::from(mir.types.width_trits(g.ty)))
        .sum();
    let data_size_trits = 7 * 27 + globals_size_trits;

    // Place `.ro` and `.data` dynamically in negative memory below `.segment code` (which starts at 0)
    // with `SEG_GAP_TRITS` separation so arbitrarily large static globals never overlap code/ro.
    let ro_base = -(ro_size_trits + SEG_GAP_TRITS);
    let data_top = if ro_size_trits > 0 {
        ro_base - SEG_GAP_TRITS
    } else {
        -SEG_GAP_TRITS
    };
    let data_base = data_top - data_size_trits;
    assert!(
        data_base > -H,
        "static ro and data segments exceed BTVM 27T negative address space"
    );

    let mut out = String::new();
    writeln!(out, ".entry 0").unwrap();
    writeln!(out, ".segment code, 0, rx").unwrap();
    out.push_str(&emitter.code);

    if !emitter.ro_labels.is_empty() || !mir.vtables.is_empty() {
        writeln!(out, ".segment ro, {ro_base}, r").unwrap();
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
        for vt in &mir.vtables {
            writeln!(out, "{}:", vt.label).unwrap();
            for &fid in &vt.methods {
                writeln!(out, "    .word __fn_{}", mir.funcs[fid.0].symbol).unwrap();
            }
        }
    }

    writeln!(out, ".segment data, {data_base}, rw").unwrap();
    writeln!(out, "__sys_blk: .word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, ".word 0").unwrap();
    writeln!(out, "__stack_base: .word 0").unwrap();
    writeln!(out, "__root_fp: .word 0").unwrap();
    for (i, g) in mir.globals.iter().enumerate() {
        let w = mir.types.width_trits(g.ty);
        writeln!(out, "__g_{i}_{}: .reserve {w}", g.name).unwrap();
    }

    out
}

struct Emitter<'a> {
    mir: &'a MirProgram,
    code: String,
    ro_floats: BTreeMap<Vec<Trit>, String>,
    ro_strings: BTreeMap<Vec<u8>, String>,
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

    fn intern_string(&mut self, bytes: &[u8]) -> String {
        if let Some(label) = self.ro_strings.get(bytes) {
            return label.clone();
        }
        let label = format!("__ro_s_{}", self.ro_strings.len());
        let mut trits = vec![0; bytes.len() * 9];
        for (byte, tryte) in bytes.iter().zip(trits.as_chunks_mut::<9>().0) {
            btvm::core::encode_balanced_into(i128::from(*byte), tryte).expect("byte fits in 9T");
        }
        self.ro_labels.push((label.clone(), trits));
        self.ro_strings.insert(bytes.to_vec(), label.clone());
        label
    }

    fn emit_crt0(&mut self) {
        let neg_h = -H;
        writeln!(self.code, "__start:").unwrap();
        // 1. Allocate dynamic stack = GUARD_TRITS (bottom none guard) + MAIN_STACK_TRITS (RW).
        writeln!(self.code, "    FILL.27 [__sys_blk], 18, 1").unwrap();
        writeln!(self.code, "    FILL.27 [__sys_blk+27], 0, 1").unwrap();
        writeln!(
            self.code,
            "    FILL.27 [__sys_blk+54], {TOTAL_STACK_TRITS}, 1"
        )
        .unwrap();
        writeln!(self.code, "    FILL.27 [__sys_blk+81], 4, 1").unwrap();
        writeln!(self.code, "    FILL.27 [__sys_blk+108], 0, 1").unwrap();
        writeln!(self.code, "    SYSCALL [__sys_blk], [__sys_blk]").unwrap();
        writeln!(self.code, "    COPY [__stack_base], [__sys_blk+27], 27").unwrap();

        // 2. Protect bottom GUARD_TRITS as inaccessible (`perms = 0`).
        writeln!(self.code, "    FILL.27 [__sys_blk], 20, 1").unwrap();
        writeln!(self.code, "    COPY [__sys_blk+27], [__stack_base], 27").unwrap();
        writeln!(self.code, "    FILL.27 [__sys_blk+54], {GUARD_TRITS}, 1").unwrap();
        writeln!(self.code, "    FILL.27 [__sys_blk+81], 0, 1").unwrap();
        writeln!(self.code, "    FILL.27 [__sys_blk+108], 0, 1").unwrap();
        writeln!(self.code, "    SYSCALL [__sys_blk], [__sys_blk]").unwrap();

        // 3. Initialize root FP at top of mapped stack and set sentinel link slots to -H.
        writeln!(
            self.code,
            "    FILL.27 [__root_fp], {}, 1",
            TOTAL_STACK_TRITS - 81
        )
        .unwrap();
        writeln!(
            self.code,
            "    ADD.27 [__root_fp], [__stack_base], [__root_fp], 1"
        )
        .unwrap();
        writeln!(self.code, "    SETFP [[__root_fp]]").unwrap();
        writeln!(self.code, "    FILL.27 [FP+0], {neg_h}, 1").unwrap();
        writeln!(self.code, "    FILL.27 [FP+27], {neg_h}, 1").unwrap();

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
        // Keep the sret destination in the root's locals, above the child's entire frame.
        let result_width = if main_fn.has_sret {
            i64::from(self.mir.types.width_trits(main_fn.return_type))
        } else {
            0
        };
        let main_io = main_fn.io_size + result_width;
        if main_fn.has_sret {
            let sret = fp_offset(54 - main_io);
            writeln!(self.code, "    FILL.27 {sret}, {result_width}, 1").unwrap();
            writeln!(self.code, "    SUB.27 {sret}, [__root_fp], {sret}, 1").unwrap();
        }
        writeln!(self.code, "    GETFP [FP-{}]", main_io - 27).unwrap();
        writeln!(self.code, "    SETFP [FP-{main_io}]").unwrap();
        writeln!(self.code, "    JAL [FP+0], __fn_{}", main_fn.symbol).unwrap();
        writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
        if main_fn.has_sret {
            let err_off = result_width - 1;
            let base = result_width;
            let c_cmp = fp_offset(-(base + 27));
            let c_val = fp_offset(-(base + 54));
            let c_rem = fp_offset(-(base + 81));
            let c_ptr = fp_offset(-(base + 108));
            let c_end = fp_offset(-(base + 135));
            let c_cnt = fp_offset(-(base + 162));
            let c_tmp = fp_offset(-(base + 189));
            let buf_end_off = base + 189;

            let std_errs: [(i64, &str, &[u8]); 11] = [
                (-1, "enosys", b"Error: ENOSYS (-1)\n"),
                (-2, "einval", b"Error: EINVAL (-2)\n"),
                (-3, "efault", b"Error: EFAULT (-3)\n"),
                (-4, "ebadf", b"Error: EBADF (-4)\n"),
                (-5, "enoent", b"Error: ENOENT (-5)\n"),
                (-6, "eacces", b"Error: EACCES (-6)\n"),
                (-7, "eexist", b"Error: EEXIST (-7)\n"),
                (-8, "enomem", b"Error: ENOMEM (-8)\n"),
                (-9, "eio", b"Error: EIO (-9)\n"),
                (-10, "espipe", b"Error: ESPIPE (-10)\n"),
                (-11, "eoverflow", b"Error: EOVERFLOW (-11)\n"),
            ];
            let err_labels: Vec<(i64, String, String, usize)> = std_errs
                .iter()
                .map(|&(code, tag, msg)| {
                    (code, tag.to_string(), self.intern_string(msg), msg.len())
                })
                .collect();
            let prefix_label = self.intern_string(b"Error: code ");

            writeln!(
                self.code,
                "    BRS.1 [FP-{result_width}], __main_ok, __main_err, __main_err"
            )
            .unwrap();
            writeln!(self.code, "__main_err:").unwrap();
            for (code, tag, _, _) in &err_labels {
                writeln!(self.code, "    FILL.27 {c_cmp}, {code}, 1").unwrap();
                writeln!(
                    self.code,
                    "    BRCMP.27 [FP-{err_off}], {c_cmp}, next, __main_err_{tag}, next"
                )
                .unwrap();
            }
            writeln!(self.code, "__main_err_custom:").unwrap();
            for (off, value) in [
                (0, "10"),
                (27, "2"),
                (54, prefix_label.as_str()),
                (81, "12"),
                (108, "0"),
            ] {
                writeln!(self.code, "    FILL.27 [__sys_blk+{off}], {value}, 1").unwrap();
            }
            writeln!(self.code, "    SYSCALL [__sys_blk], [__sys_blk]").unwrap();
            writeln!(self.code, "    FILL.27 {c_tmp}, {buf_end_off}, 1").unwrap();
            writeln!(self.code, "    SUB.27 {c_end}, [__root_fp], {c_tmp}, 1").unwrap();
            writeln!(self.code, "    FILL.27 {c_tmp}, 9, 1").unwrap();
            writeln!(self.code, "    SUB.27 {c_ptr}, {c_end}, {c_tmp}, 1").unwrap();
            writeln!(self.code, "    FILL.9 [{c_ptr}], 10, 1").unwrap();
            writeln!(self.code, "    ABS.27 {c_val}, [FP-{err_off}], 1").unwrap();
            writeln!(self.code, "    FILL.27 {c_cmp}, 10, 1").unwrap();
            writeln!(self.code, "__main_err_digit_loop:").unwrap();
            writeln!(
                self.code,
                "    DIVR.27 {c_val}, {c_rem}, {c_val}, {c_cmp}, 1"
            )
            .unwrap();
            writeln!(self.code, "    FILL.27 {c_tmp}, 9, 1").unwrap();
            writeln!(self.code, "    SUB.27 {c_ptr}, {c_ptr}, {c_tmp}, 1").unwrap();
            writeln!(self.code, "    FILL.27 {c_tmp}, 48, 1").unwrap();
            writeln!(self.code, "    ADD.27 {c_rem}, {c_rem}, {c_tmp}, 1").unwrap();
            writeln!(self.code, "    COPY [{c_ptr}], {c_rem}, 9").unwrap();
            writeln!(
                self.code,
                "    BRS.27 {c_val}, __main_err_digit_done, __main_err_digit_done, __main_err_digit_loop"
            )
            .unwrap();
            writeln!(self.code, "__main_err_digit_done:").unwrap();
            writeln!(
                self.code,
                "    BRS.27 [FP-{err_off}], __main_err_neg, __main_err_send_num, __main_err_send_num"
            )
            .unwrap();
            writeln!(self.code, "__main_err_neg:").unwrap();
            writeln!(self.code, "    FILL.27 {c_tmp}, 9, 1").unwrap();
            writeln!(self.code, "    SUB.27 {c_ptr}, {c_ptr}, {c_tmp}, 1").unwrap();
            writeln!(self.code, "    FILL.9 [{c_ptr}], 45, 1").unwrap();
            writeln!(self.code, "__main_err_send_num:").unwrap();
            writeln!(self.code, "    SUB.27 {c_cnt}, {c_end}, {c_ptr}, 1").unwrap();
            writeln!(self.code, "    FILL.27 {c_tmp}, 9, 1").unwrap();
            writeln!(self.code, "    DIV.27 {c_cnt}, {c_cnt}, {c_tmp}, 1").unwrap();
            writeln!(self.code, "    COPY [__sys_blk+54], {c_ptr}, 27").unwrap();
            writeln!(self.code, "    COPY [__sys_blk+81], {c_cnt}, 27").unwrap();
            writeln!(self.code, "    JMP __main_err_write").unwrap();
            for (_, tag, ro_label, byte_len) in &err_labels {
                writeln!(self.code, "__main_err_{tag}:").unwrap();
                writeln!(self.code, "    FILL.27 [__sys_blk+54], {ro_label}, 1").unwrap();
                writeln!(self.code, "    FILL.27 [__sys_blk+81], {byte_len}, 1").unwrap();
                writeln!(self.code, "    JMP __main_err_write").unwrap();
            }
            writeln!(self.code, "__main_err_write:").unwrap();
            for (off, value) in [(0, "10"), (27, "2"), (108, "0")] {
                writeln!(self.code, "    FILL.27 [__sys_blk+{off}], {value}, 1").unwrap();
            }
            writeln!(self.code, "    SYSCALL [__sys_blk], [__sys_blk]").unwrap();
            writeln!(self.code, "    FILL.27 [__sys_blk+27], 1, 1").unwrap();
            writeln!(self.code, "    JMP __main_exit").unwrap();
            writeln!(self.code, "__main_ok:").unwrap();
            writeln!(
                self.code,
                "    COPY [__sys_blk+27], [FP-{}], 27",
                result_width - 1
            )
            .unwrap();
            writeln!(self.code, "__main_exit:").unwrap();
        } else {
            writeln!(
                self.code,
                "    COPY [__sys_blk+27], [FP-{}], 27",
                main_io - 54
            )
            .unwrap();
        }
        writeln!(self.code, "    FILL.27 [__sys_blk], 0, 1").unwrap();
        writeln!(self.code, "    SYSCALL [__sys_blk], [__sys_blk]").unwrap();
        writeln!(self.code, "    HALT").unwrap();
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

    fn scratch_const(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 56))
    }

    fn scratch_addr(&self, func: &MirFunc, slot: usize) -> String {
        debug_assert!(slot < 5);
        let neg = func.locals_trits + 83 + (slot as i64) * 27;
        fp_offset(-neg)
    }

    fn scratch_loop(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 218))
    }

    fn resolve_place_addr(
        &mut self,
        func: &MirFunc,
        place: Place,
        extra_delta: i64,
        slot: usize,
    ) -> String {
        let total_off = place.offset_trits + extra_delta;
        match place.root {
            PlaceRoot::Local(id) => {
                let neg = func.locals[id.0].fp_neg_offset - total_off;
                fp_offset(-neg)
            }
            PlaceRoot::IndirectLocal(lid) => {
                let ptr_slot = fp_offset(-func.locals[lid.0].fp_neg_offset);
                self.indirect_ptr_with_offset(func, &ptr_slot, total_off, slot)
            }
            PlaceRoot::Param(idx) => {
                let pos = func.params[idx].fp_offset + total_off;
                fp_offset(pos)
            }
            PlaceRoot::ReturnSlot => fp_offset(54 + total_off),
            PlaceRoot::Global(idx) => {
                let name = &self.mir.globals[idx].name;
                if total_off == 0 {
                    format!("[__g_{idx}_{name}]")
                } else if total_off > 0 {
                    format!("[__g_{idx}_{name}+{total_off}]")
                } else {
                    format!("[__g_{idx}_{name}{total_off}]")
                }
            }
            PlaceRoot::IndirectParam(idx) => {
                let ptr_slot = fp_offset(func.params[idx].fp_offset);
                self.indirect_ptr_with_offset(func, &ptr_slot, total_off, slot)
            }
            PlaceRoot::SretPtr => self.indirect_ptr_with_offset(func, "[FP+54]", total_off, slot),
        }
    }

    fn indirect_ptr_with_offset(
        &mut self,
        func: &MirFunc,
        ptr_slot: &str,
        offset: i64,
        slot: usize,
    ) -> String {
        if offset == 0 {
            format!("[{ptr_slot}]")
        } else {
            let t_const = self.scratch_const(func);
            let t_addr = self.scratch_addr(func, slot);
            writeln!(self.code, "    FILL.27 {t_const}, {offset}, 1").unwrap();
            writeln!(self.code, "    ADD.27 {t_addr}, {ptr_slot}, {t_const}, 1").unwrap();
            format!("[{t_addr}]")
        }
    }

    fn emit_addr_of(&mut self, func: &MirFunc, dst_27t: &str, place: Place) {
        let total_off = place.offset_trits;
        let t_const = self.scratch_const(func);
        match place.root {
            PlaceRoot::Local(id) => {
                let signed_off = -(func.locals[id.0].fp_neg_offset - total_off);
                writeln!(self.code, "    GETFP {dst_27t}").unwrap();
                if signed_off != 0 {
                    writeln!(self.code, "    FILL.27 {t_const}, {signed_off}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {dst_27t}, {dst_27t}, {t_const}, 1").unwrap();
                }
            }
            PlaceRoot::Param(idx) => {
                let signed_off = func.params[idx].fp_offset + total_off;
                writeln!(self.code, "    GETFP {dst_27t}").unwrap();
                writeln!(self.code, "    FILL.27 {t_const}, {signed_off}, 1").unwrap();
                writeln!(self.code, "    ADD.27 {dst_27t}, {dst_27t}, {t_const}, 1").unwrap();
            }
            PlaceRoot::ReturnSlot => {
                let signed_off = 54 + total_off;
                writeln!(self.code, "    GETFP {dst_27t}").unwrap();
                writeln!(self.code, "    FILL.27 {t_const}, {signed_off}, 1").unwrap();
                writeln!(self.code, "    ADD.27 {dst_27t}, {dst_27t}, {t_const}, 1").unwrap();
            }
            PlaceRoot::IndirectLocal(lid) => {
                let ptr_slot = fp_offset(-func.locals[lid.0].fp_neg_offset);
                if total_off == 0 {
                    writeln!(self.code, "    COPY {dst_27t}, {ptr_slot}, 27").unwrap();
                } else {
                    writeln!(self.code, "    FILL.27 {t_const}, {total_off}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {dst_27t}, {ptr_slot}, {t_const}, 1").unwrap();
                }
            }
            PlaceRoot::IndirectParam(idx) => {
                let ptr_slot = fp_offset(func.params[idx].fp_offset);
                if total_off == 0 {
                    writeln!(self.code, "    COPY {dst_27t}, {ptr_slot}, 27").unwrap();
                } else {
                    writeln!(self.code, "    FILL.27 {t_const}, {total_off}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {dst_27t}, {ptr_slot}, {t_const}, 1").unwrap();
                }
            }
            PlaceRoot::SretPtr => {
                if total_off == 0 {
                    writeln!(self.code, "    COPY {dst_27t}, [FP+54], 27").unwrap();
                } else {
                    writeln!(self.code, "    FILL.27 {t_const}, {total_off}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {dst_27t}, [FP+54], {t_const}, 1").unwrap();
                }
            }
            PlaceRoot::Global(idx) => {
                let name = &self.mir.globals[idx].name;
                if total_off == 0 {
                    writeln!(self.code, "    FILL.27 {dst_27t}, __g_{idx}_{name}, 1").unwrap();
                } else if total_off > 0 {
                    writeln!(
                        self.code,
                        "    FILL.27 {dst_27t}, __g_{idx}_{name}+{total_off}, 1"
                    )
                    .unwrap();
                } else {
                    writeln!(
                        self.code,
                        "    FILL.27 {dst_27t}, __g_{idx}_{name}{total_off}, 1"
                    )
                    .unwrap();
                }
            }
        }
    }

    fn emit_stack_probe_range(&mut self, start_neg: i64, end_neg: i64) {
        if end_neg < start_neg {
            return;
        }
        let mut off = start_neg;
        while off < end_neg {
            writeln!(self.code, "    FILL.1 {}, 0, 1", fp_offset(-off)).unwrap();
            off += GUARD_TRITS;
        }
        writeln!(self.code, "    FILL.1 {}, 0, 1", fp_offset(-end_neg)).unwrap();
    }

    fn emit_func(&mut self, func: &MirFunc) {
        if func.source_line > 0 {
            if let Some(ref file) = func.source_file {
                writeln!(self.code, "; {}:{}", file, func.source_line).unwrap();
            } else {
                writeln!(self.code, "; line {}", func.source_line).unwrap();
            }
        }
        writeln!(self.code, "__fn_{}:", func.symbol).unwrap();
        let frame_locals = func.locals_trits + CODEGEN_SCRATCH_TRITS;
        let probed_to = if frame_locals >= GUARD_TRITS {
            self.emit_stack_probe_range(GUARD_TRITS, frame_locals);
            frame_locals
        } else {
            0
        };
        for (idx, bb) in func.blocks.iter().enumerate() {
            writeln!(self.code, "__fn_{}_bb{idx}:", func.symbol).unwrap();
            let mut last_line = 0u32;
            for stmt in &bb.stmts {
                if let MirStmt::SourceLine(line) = *stmt {
                    if line > 0 && line != last_line {
                        writeln!(self.code, "    ; line {line}").unwrap();
                        last_line = line;
                    }
                    continue;
                }
                self.emit_stmt(func, frame_locals, probed_to, stmt);
            }
            let next_bb = (idx + 1 < func.blocks.len()).then_some(BlockId(idx + 1));
            self.emit_term(func, &bb.term, next_bb);
        }
    }

    fn syscall_words(&self, func: &MirFunc, buf: Place) -> [String; 5] {
        let PlaceRoot::Local(id) = buf.root else {
            unreachable!("syscall buffer is a frame local")
        };
        let start = buf.offset_trits - func.locals[id.0].fp_neg_offset;
        std::array::from_fn(|i| fp_offset(start + (i as i64) * 27))
    }

    fn emit_stmt(&mut self, func: &MirFunc, frame_locals: i64, probed_to: i64, stmt: &MirStmt) {
        match stmt {
            MirStmt::LifetimeStart(_) | MirStmt::SourceLine(_) => {}
            MirStmt::ConstString { dst, bytes } => {
                let data = if bytes.is_empty() {
                    (-H).to_string()
                } else {
                    self.intern_string(bytes)
                };
                let cap = if bytes.is_empty() { 0 } else { -1 };
                for (offset, value) in [
                    (0, data),
                    (27, bytes.len().to_string()),
                    (54, cap.to_string()),
                ] {
                    let field = self.resolve_place_addr(func, *dst, offset, 0);
                    writeln!(self.code, "    FILL.27 {field}, {value}, 1").unwrap();
                }
            }
            MirStmt::SysMemMap {
                sys_buf,
                dst_addr,
                dst_status,
                len_trits,
            } => {
                let [sys, a0, a1, a2, a3] = self.syscall_words(func, *sys_buf);
                let len = self.resolve_place_addr(func, *len_trits, 0, 0);
                writeln!(self.code, "    FILL.27 {sys}, 18, 1").unwrap();
                writeln!(self.code, "    FILL.27 {a0}, 0, 1").unwrap();
                writeln!(self.code, "    COPY {a1}, {len}, 27").unwrap();
                writeln!(self.code, "    FILL.27 {a2}, 4, 1").unwrap();
                writeln!(self.code, "    FILL.27 {a3}, 0, 1").unwrap();
                writeln!(self.code, "    SYSCALL {sys}, {sys}").unwrap();
                let addr = self.resolve_place_addr(func, *dst_addr, 0, 0);
                writeln!(self.code, "    COPY {addr}, {a0}, 27").unwrap();
                let status = self.resolve_place_addr(func, *dst_status, 0, 0);
                writeln!(self.code, "    COPY {status}, {sys}, 27").unwrap();
            }
            MirStmt::SysMemUnmap {
                sys_buf,
                addr,
                len_trits,
            } => {
                let [sys, a0, a1, a2, _] = self.syscall_words(func, *sys_buf);
                let data = self.resolve_place_addr(func, *addr, 0, 0);
                let len = self.resolve_place_addr(func, *len_trits, 0, 1);
                writeln!(self.code, "    FILL.27 {sys}, 19, 1").unwrap();
                writeln!(self.code, "    COPY {a0}, {data}, 27").unwrap();
                writeln!(self.code, "    COPY {a1}, {len}, 27").unwrap();
                writeln!(self.code, "    FILL.27 {a2}, 0, 2").unwrap();
                writeln!(self.code, "    SYSCALL {sys}, {sys}").unwrap();
            }
            MirStmt::CopyDynamic {
                dst_addr,
                src_addr,
                len_trits,
            } => {
                let dst = self.resolve_place_addr(func, *dst_addr, 0, 0);
                let src = self.resolve_place_addr(func, *src_addr, 0, 1);
                let len = self.resolve_place_addr(func, *len_trits, 0, 2);
                let copy = self.next_label("copy");
                let done = self.next_label("copy_done");
                writeln!(self.code, "    BRS.27 {len}, {copy}, {done}, {copy}").unwrap();
                writeln!(self.code, "{copy}:").unwrap();
                // Materialize pointer values so projected indirect headers do not
                // require more levels of indirection than TASM supports.
                let dst_ptr = self.scratch_w27(func);
                let src_ptr = self.scratch_loop(func);
                writeln!(self.code, "    COPY {dst_ptr}, {dst}, 27").unwrap();
                writeln!(self.code, "    COPY {src_ptr}, {src}, 27").unwrap();
                writeln!(self.code, "    COPY [{dst_ptr}], [{src_ptr}], {len}").unwrap();
                writeln!(self.code, "{done}:").unwrap();
            }
            MirStmt::DynamicBoundsCheck { index, len } => {
                let idx = self.resolve_place_addr(func, *index, 0, 0);
                let len = self.resolve_place_addr(func, *len, 0, 1);
                let check = self.next_label("bounds");
                let fault = self.next_label("bounds_fault");
                let ok = self.next_label("bounds_ok");
                writeln!(self.code, "    BRS.27 {idx}, {fault}, {check}, {check}").unwrap();
                writeln!(self.code, "{check}:").unwrap();
                writeln!(
                    self.code,
                    "    BRCMP.27 {idx}, {len}, {ok}, {fault}, {fault}"
                )
                .unwrap();
                writeln!(self.code, "{fault}:").unwrap();
                writeln!(self.code, "    TRAP -1").unwrap();
                writeln!(self.code, "{ok}:").unwrap();
            }
            MirStmt::AddrOf { dst, src } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                self.emit_addr_of(func, &d, *src);
            }
            MirStmt::DynamicIndexAddr {
                dst_ptr: dst,
                data_addr: ptr,
                index: count,
                stride_trits,
            }
            | MirStmt::PtrOffset {
                dst,
                ptr,
                count,
                stride_trits,
            } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let p = self.resolve_place_addr(func, *ptr, 0, 1);
                if *stride_trits == 0 {
                    if dst != ptr {
                        writeln!(self.code, "    COPY {d}, {p}, 27").unwrap();
                    }
                } else {
                    let c = self.resolve_place_addr(func, *count, 0, 2);
                    let t_const = self.scratch_const(func);
                    let t_w27 = self.scratch_w27(func);
                    writeln!(self.code, "    FILL.27 {t_const}, {stride_trits}, 1").unwrap();
                    writeln!(self.code, "    MUL.27 {t_w27}, {c}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {d}, {p}, {t_w27}, 1").unwrap();
                }
            }
            MirStmt::AsmBlock { parts, .. } => {
                let mut rendered = String::new();
                for part in parts {
                    match part {
                        MirAsmPart::Raw(text) => rendered.push_str(text),
                        MirAsmPart::PlaceAddr(place) => {
                            let s = self.resolve_place_addr(func, *place, 0, 0);
                            rendered.push_str(&s);
                        }
                        MirAsmPart::IndirectPtrPlace(place) => {
                            let inner = self.resolve_place_addr(func, *place, 0, 0);
                            rendered.push('[');
                            rendered.push_str(&inner);
                            rendered.push(']');
                        }
                    }
                }
                for line in rendered.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        writeln!(self.code, "    {trimmed}").unwrap();
                    }
                }
            }
            MirStmt::BoundsCheck { index, len } => {
                if *len == 0 {
                    writeln!(self.code, "    TRAP 1").unwrap();
                    return;
                }
                let idx = self.resolve_place_addr(func, *index, 0, 0);
                let t_const = self.scratch_const(func);
                let nonneg_lbl = self.next_label("bnd_nonneg");
                let ok_lbl = self.next_label("bnd_ok");
                let oob_lbl = self.next_label("bnd_oob");
                writeln!(
                    self.code,
                    "    BRS.27 {idx}, {oob_lbl}, {nonneg_lbl}, {nonneg_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{nonneg_lbl}:").unwrap();
                writeln!(self.code, "    FILL.27 {t_const}, {len}, 1").unwrap();
                writeln!(
                    self.code,
                    "    BRCMP.27 {idx}, {t_const}, {ok_lbl}, {oob_lbl}, {oob_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{oob_lbl}:").unwrap();
                writeln!(self.code, "    TRAP 1").unwrap();
                writeln!(self.code, "{ok_lbl}:").unwrap();
            }
            MirStmt::IndexAddr {
                dst_ptr,
                base,
                index,
                stride_trits,
            } => {
                let d_ptr = self.resolve_place_addr(func, *dst_ptr, 0, 0);
                self.emit_addr_of(func, &d_ptr, *base);
                if *stride_trits > 0 {
                    let idx = self.resolve_place_addr(func, *index, 0, 1);
                    let t_const = self.scratch_const(func);
                    let t_w27 = self.scratch_w27(func);
                    writeln!(self.code, "    FILL.27 {t_const}, {stride_trits}, 1").unwrap();
                    writeln!(self.code, "    MUL.27 {t_w27}, {idx}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {d_ptr}, {d_ptr}, {t_w27}, 1").unwrap();
                }
            }
            MirStmt::ConstInt { dst, value } => {
                let w = self.mir.types.width_trits(dst.ty);
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                writeln!(self.code, "    FILL.{w} {addr}, {value}, 1").unwrap();
            }
            MirStmt::ConstTrit { dst, value } => {
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                writeln!(self.code, "    FILL.1 {addr}, {value}, 1").unwrap();
            }
            MirStmt::ConstBool { dst, value } => {
                let v = if *value { 1 } else { -1 };
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                writeln!(self.code, "    FILL.1 {addr}, {v}, 1").unwrap();
            }
            MirStmt::ConstFloat { dst, value } => {
                let w = self.mir.types.width_trits(dst.ty);
                let addr = self.resolve_place_addr(func, *dst, 0, 0);
                if *value == DecodedFloat::Zero {
                    writeln!(self.code, "    FILL.1 {addr}, 0, {w}").unwrap();
                } else {
                    let ro = self.intern_float(*value, dst.ty);
                    writeln!(self.code, "    COPY {addr}, [{ro}], {w}").unwrap();
                }
            }
            MirStmt::ZeroRange {
                dst,
                offset_trits,
                len_trits,
            } => {
                if *len_trits > 0 {
                    let addr = self.resolve_place_addr(func, *dst, *offset_trits, 0);
                    writeln!(self.code, "    FILL.1 {addr}, 0, {len_trits}").unwrap();
                }
            }
            MirStmt::Copy { dst, src } | MirStmt::BoolToTrit { dst, src } => {
                let w = self.mir.types.width_trits(dst.ty);
                if dst != src && w > 0 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
            MirStmt::WidenInt { dst, src } => {
                let from_w = i64::from(self.mir.types.width_trits(src.ty));
                let to_w = i64::from(self.mir.types.width_trits(dst.ty));
                let d0 = self.resolve_place_addr(func, *dst, 0, 0);
                let s0 = self.resolve_place_addr(func, *src, 0, 1);
                if dst != src {
                    writeln!(self.code, "    COPY {d0}, {s0}, {from_w}").unwrap();
                }
                let d_tail = self.resolve_place_addr(func, *dst, from_w, 0);
                writeln!(self.code, "    FILL.1 {d_tail}, 0, {}", to_w - from_w).unwrap();
            }
            MirStmt::NarrowInt { dst, src } => {
                let w = self.mir.types.width_trits(dst.ty);
                if dst != src && w > 0 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                }
            }
            MirStmt::IntToFloat { dst, src } => {
                let suffix = self.mir.types.width_trits(dst.ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let from_w = i64::from(self.mir.types.width_trits(src.ty));
                if from_w == 27 {
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    ITOF.{suffix} {d}, {s}, 1").unwrap();
                } else {
                    let s0 = self.resolve_place_addr(func, *src, 0, 1);
                    let w0 = self.scratch_w27(func);
                    let w_tail = self.scratch_w27_plus(func, from_w);
                    writeln!(self.code, "    COPY {w0}, {s0}, {from_w}").unwrap();
                    writeln!(self.code, "    FILL.1 {w_tail}, 0, {}", 27 - from_w).unwrap();
                    writeln!(self.code, "    ITOF.{suffix} {d}, {w0}, 1").unwrap();
                }
            }
            MirStmt::FloatToInt { dst, src } => {
                let f_suffix = self.mir.types.width_trits(src.ty);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                let to_w = self.mir.types.width_trits(dst.ty);
                if to_w == 27 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FTOI.{f_suffix} {d}, {s}, 1").unwrap();
                } else {
                    let w0 = self.scratch_w27(func);
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FTOI.{f_suffix} {w0}, {s}, 1").unwrap();
                    writeln!(self.code, "    COPY {d}, {w0}, {to_w}").unwrap();
                }
            }
            MirStmt::FloatCvt { dst, src } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                let op = match (src.ty, dst.ty) {
                    (Type::F27, Type::F54) => "FCVT.27to54",
                    (Type::F54, Type::F27) => "FCVT.54to27",
                    _ => unreachable!("invalid float conversion"),
                };
                writeln!(self.code, "    {op} {d}, {s}, 1").unwrap();
            }
            MirStmt::Unary { dst, op, src } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                match op {
                    UnaryOp::Neg => {
                        let w = self.mir.types.width_trits(src.ty);
                        if src.ty.is_float() {
                            writeln!(self.code, "    FNEG.{w} {d}, {s}, 1").unwrap();
                        } else {
                            writeln!(self.code, "    NEG.{w} {d}, {s}, 1").unwrap();
                        }
                    }
                    UnaryOp::NotBool | UnaryOp::NotTrit => {
                        writeln!(self.code, "    NOT {d}, {s}, 1").unwrap();
                    }
                    UnaryOp::Deref => unreachable!("deref lowered via IndirectLocal"),
                }
            }
            MirStmt::Cmp3 { dst, lhs, rhs } => {
                let w = self.mir.types.width_trits(lhs.ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let l = self.resolve_place_addr(func, *lhs, 0, 1);
                let r = self.resolve_place_addr(func, *rhs, 0, 2);
                writeln!(self.code, "    CMP.{w} {d}, {l}, {r}, 1").unwrap();
            }
            MirStmt::Binary { dst, op, lhs, rhs } => {
                self.emit_binary(func, *dst, *op, *lhs, *rhs);
            }
            MirStmt::VecFillConstInt {
                dst,
                value,
                elem_ty,
                len,
            } => {
                if *len > 0 {
                    let w = self.mir.types.width_trits(*elem_ty);
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FILL.{w} {d}, {value}, {len}").unwrap();
                }
            }
            MirStmt::VecFillConstTrit { dst, value, len } => {
                if *len > 0 {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FILL.1 {d}, {value}, {len}").unwrap();
                }
            }
            MirStmt::VecFillConstBool { dst, value, len } => {
                if *len > 0 {
                    let v = if *value { 1 } else { -1 };
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    writeln!(self.code, "    FILL.1 {d}, {v}, {len}").unwrap();
                }
            }
            MirStmt::VecRepeatCopy {
                dst,
                elem,
                elem_width_trits,
                len,
            } => {
                if *len == 0 || *elem_width_trits == 0 {
                    return;
                }
                if *len <= 8 {
                    for i in 0..*len {
                        let off = i64::from(i * *elem_width_trits);
                        let d = self.resolve_place_addr(func, *dst, off, 0);
                        let s = self.resolve_place_addr(func, *elem, 0, 1);
                        writeln!(self.code, "    COPY {d}, {s}, {elem_width_trits}").unwrap();
                    }
                } else {
                    let ptr_d = self.scratch_addr(func, 3);
                    let ptr_s = self.scratch_addr(func, 4);
                    let t_loop = self.scratch_loop(func);
                    let t_const = self.scratch_const(func);
                    self.emit_addr_of(func, &ptr_d, *dst);
                    self.emit_addr_of(func, &ptr_s, *elem);
                    writeln!(self.code, "    FILL.27 {t_loop}, {len}, 1").unwrap();
                    let loop_lbl = self.next_label("vrepl_loop");
                    let done_lbl = self.next_label("vrepl_done");
                    writeln!(self.code, "{loop_lbl}:").unwrap();
                    writeln!(
                        self.code,
                        "    COPY [{ptr_d}], [{ptr_s}], {elem_width_trits}"
                    )
                    .unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, 1, 1").unwrap();
                    writeln!(self.code, "    SUB.27 {t_loop}, {t_loop}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, {elem_width_trits}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {ptr_d}, {ptr_d}, {t_const}, 1").unwrap();
                    writeln!(
                        self.code,
                        "    BRS.27 {t_loop}, {done_lbl}, {done_lbl}, {loop_lbl}"
                    )
                    .unwrap();
                    writeln!(self.code, "{done_lbl}:").unwrap();
                }
            }
            MirStmt::VecUnary {
                dst,
                op,
                src,
                elem_ty,
                len,
            } => {
                if *len == 0 {
                    return;
                }
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let s = self.resolve_place_addr(func, *src, 0, 1);
                let w = self.mir.types.width_trits(*elem_ty);
                match op {
                    UnaryOp::Neg => {
                        let m = if elem_ty.is_float() { "FNEG" } else { "NEG" };
                        writeln!(self.code, "    {m}.{w} {d}, {s}, {len}").unwrap();
                    }
                    UnaryOp::NotTrit => {
                        writeln!(self.code, "    NOT {d}, {s}, {len}").unwrap();
                    }
                    UnaryOp::NotBool => unreachable!("bool vectors do not have `!`"),
                    UnaryOp::Deref => unreachable!("deref lowered via IndirectLocal"),
                }
            }
            MirStmt::VecBinary {
                dst,
                op,
                lhs,
                rhs,
                elem_ty,
                len,
            } => {
                if *len == 0 {
                    return;
                }
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let l = self.resolve_place_addr(func, *lhs, 0, 1);
                let r = self.resolve_place_addr(func, *rhs, 0, 2);
                let w = self.mir.types.width_trits(*elem_ty);
                let is_f = elem_ty.is_float();
                match op {
                    BinaryOp::Add => {
                        let m = if is_f { "FADD" } else { "ADD" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Sub => {
                        let m = if is_f { "FSUB" } else { "SUB" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Mul => {
                        let m = if is_f { "FMUL" } else { "MUL" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Div => {
                        let m = if is_f { "FDIV" } else { "DIV" };
                        writeln!(self.code, "    {m}.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::Mod => {
                        writeln!(self.code, "    REM.{w} {d}, {l}, {r}, {len}").unwrap();
                    }
                    BinaryOp::TritAnd => {
                        writeln!(self.code, "    AND {d}, {l}, {r}, {len}").unwrap()
                    }
                    BinaryOp::TritXor => {
                        writeln!(self.code, "    XOR {d}, {l}, {r}, {len}").unwrap()
                    }
                    BinaryOp::TritOr => writeln!(self.code, "    OR {d}, {l}, {r}, {len}").unwrap(),
                    _ => unreachable!("unsupported vector binary op"),
                }
            }
            MirStmt::VecSum {
                dst,
                src,
                elem_ty,
                len,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                if *len == 0 {
                    writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                } else {
                    let s = self.resolve_place_addr(func, *src, 0, 1);
                    writeln!(self.code, "    SUM.{w} {d}, {s}, {len}").unwrap();
                }
            }
            MirStmt::ListSum {
                dst,
                data_addr,
                len,
                elem_ty,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let a = self.resolve_place_addr(func, *data_addr, 0, 1);
                let n = self.resolve_place_addr(func, *len, 0, 2);
                let empty_lbl = self.next_label("lsum_empty");
                let non_empty_lbl = self.next_label("lsum_go");
                let done_lbl = self.next_label("lsum_done");
                writeln!(
                    self.code,
                    "    BRS.27 {n}, {empty_lbl}, {empty_lbl}, {non_empty_lbl}"
                )
                .unwrap();
                writeln!(self.code, "{empty_lbl}:").unwrap();
                writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                writeln!(self.code, "    JMP {done_lbl}").unwrap();
                writeln!(self.code, "{non_empty_lbl}:").unwrap();
                let ptr_slot = self.scratch_w27(func);
                writeln!(self.code, "    COPY {ptr_slot}, {a}, 27").unwrap();
                writeln!(self.code, "    SUM.{w} {d}, [{ptr_slot}], {n}").unwrap();
                writeln!(self.code, "{done_lbl}:").unwrap();
            }
            MirStmt::VecDot {
                dst,
                lhs,
                rhs,
                elem_ty,
                len,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                if *len == 0 {
                    writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                } else {
                    let l = self.resolve_place_addr(func, *lhs, 0, 1);
                    let r = self.resolve_place_addr(func, *rhs, 0, 2);
                    writeln!(self.code, "    DOT.{w} {d}, {l}, {r}, {len}").unwrap();
                }
            }
            MirStmt::VecTDot {
                dst,
                int_vec,
                trit_vec,
                elem_ty,
                len,
            } => {
                let w = self.mir.types.width_trits(*elem_ty);
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                if *len == 0 {
                    writeln!(self.code, "    FILL.{w} {d}, 0, 1").unwrap();
                } else {
                    let a = self.resolve_place_addr(func, *int_vec, 0, 1);
                    let b = self.resolve_place_addr(func, *trit_vec, 0, 2);
                    writeln!(self.code, "    TDOT.{w} {d}, {a}, {b}, {len}").unwrap();
                }
            }
            MirStmt::VecSelect3 {
                dst,
                mask,
                neg,
                zero,
                pos,
                elem_ty,
                len,
            } => {
                let ew = self.mir.types.width_trits(*elem_ty);
                if *len == 0 || ew == 0 {
                    return;
                }
                if matches!(ew, 1 | 3 | 9 | 27) {
                    let d = self.resolve_place_addr(func, *dst, 0, 0);
                    let c = self.resolve_place_addr(func, *mask, 0, 1);
                    let n = self.resolve_place_addr(func, *neg, 0, 2);
                    let z = self.resolve_place_addr(func, *zero, 0, 3);
                    let p = self.resolve_place_addr(func, *pos, 0, 4);
                    writeln!(self.code, "    SEL3.{ew} {d}, {c}, {n}, {z}, {p}, {len}").unwrap();
                } else {
                    let pd = self.scratch_addr(func, 0);
                    let pm = self.scratch_addr(func, 1);
                    let pn = self.scratch_addr(func, 2);
                    let pz = self.scratch_addr(func, 3);
                    let pp = self.scratch_addr(func, 4);
                    let t_loop = self.scratch_loop(func);
                    let t_const = self.scratch_const(func);
                    self.emit_addr_of(func, &pd, *dst);
                    self.emit_addr_of(func, &pm, *mask);
                    self.emit_addr_of(func, &pn, *neg);
                    self.emit_addr_of(func, &pz, *zero);
                    self.emit_addr_of(func, &pp, *pos);
                    writeln!(self.code, "    FILL.27 {t_loop}, {len}, 1").unwrap();
                    let loop_lbl = self.next_label("sel_loop");
                    let neg_lbl = self.next_label("sel_neg");
                    let zero_lbl = self.next_label("sel_zero");
                    let pos_lbl = self.next_label("sel_pos");
                    let step_lbl = self.next_label("sel_step");
                    let done_lbl = self.next_label("sel_done");
                    writeln!(self.code, "{loop_lbl}:").unwrap();
                    writeln!(
                        self.code,
                        "    BR3 [{pm}], {neg_lbl}, {zero_lbl}, {pos_lbl}"
                    )
                    .unwrap();
                    writeln!(self.code, "{neg_lbl}:").unwrap();
                    writeln!(self.code, "    COPY [{pd}], [{pn}], {ew}").unwrap();
                    writeln!(self.code, "    JMP {step_lbl}").unwrap();
                    writeln!(self.code, "{zero_lbl}:").unwrap();
                    writeln!(self.code, "    COPY [{pd}], [{pz}], {ew}").unwrap();
                    writeln!(self.code, "    JMP {step_lbl}").unwrap();
                    writeln!(self.code, "{pos_lbl}:").unwrap();
                    writeln!(self.code, "    COPY [{pd}], [{pp}], {ew}").unwrap();
                    writeln!(self.code, "{step_lbl}:").unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, 1, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pm}, {pm}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    SUB.27 {t_loop}, {t_loop}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    FILL.27 {t_const}, {ew}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pd}, {pd}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pn}, {pn}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pz}, {pz}, {t_const}, 1").unwrap();
                    writeln!(self.code, "    ADD.27 {pp}, {pp}, {t_const}, 1").unwrap();
                    writeln!(
                        self.code,
                        "    BRS.27 {t_loop}, {done_lbl}, {done_lbl}, {loop_lbl}"
                    )
                    .unwrap();
                    writeln!(self.code, "{done_lbl}:").unwrap();
                }
            }
            MirStmt::VtableAddr { dst, vtable_id } => {
                let d = self.resolve_place_addr(func, *dst, 0, 0);
                let label = &self.mir.vtables[vtable_id.0].label;
                writeln!(self.code, "    FILL.27 {d}, {label}, 1").unwrap();
            }
            MirStmt::IfaceCall {
                dst,
                receiver,
                iface_id,
                method_idx,
                args,
            } => {
                let layout = compute_iface_call_layout(&self.mir.types, *iface_id, *method_idx);
                let child_fp_neg = frame_locals + layout.total_io_size;
                let first_probe = probed_to + GUARD_TRITS;
                if child_fp_neg >= first_probe {
                    self.emit_stack_probe_range(first_probe, child_fp_neg);
                }
                writeln!(self.code, "    GETFP {}", fp_offset(-(child_fp_neg - 27))).unwrap();
                if layout.has_sret {
                    let sret_dst = dst.expect("composite iface call requires sret destination");
                    let slot_addr = fp_offset(-(child_fp_neg - 54));
                    self.emit_addr_of(func, &slot_addr, sret_dst);
                }
                let vt_ptr = self.resolve_place_addr(func, *receiver, 27, 0);
                let t_w27 = self.scratch_w27(func);
                writeln!(self.code, "    COPY {t_w27}, {vt_ptr}, 27").unwrap();
                if *method_idx > 0 {
                    let t_const = self.scratch_const(func);
                    writeln!(
                        self.code,
                        "    FILL.27 {t_const}, {}, 1",
                        (*method_idx as i64) * 27
                    )
                    .unwrap();
                    writeln!(self.code, "    ADD.27 {t_w27}, {t_w27}, {t_const}, 1").unwrap();
                }
                let target_slot = fp_offset(-(child_fp_neg - layout.target_offset));
                writeln!(self.code, "    COPY {target_slot}, [{t_w27}], 27").unwrap();

                let data_ptr = self.resolve_place_addr(func, *receiver, 0, 0);
                let self_slot = fp_offset(-(child_fp_neg - layout.self_fp_offset));
                writeln!(self.code, "    COPY {self_slot}, {data_ptr}, 27").unwrap();

                for (arg, param) in args.iter().zip(&layout.params) {
                    let d_slot = fp_offset(-(child_fp_neg - param.fp_offset));
                    match arg {
                        CallArg::ByValue(arg_place) => {
                            let w = self.mir.types.width_trits(param.ty);
                            if w > 0 {
                                let s = self.resolve_place_addr(func, *arg_place, 0, 0);
                                writeln!(self.code, "    COPY {d_slot}, {s}, {w}").unwrap();
                            }
                        }
                        CallArg::ByAddr(arg_place) => {
                            self.emit_addr_of(func, &d_slot, *arg_place);
                        }
                    }
                }
                writeln!(self.code, "    SETFP {}", fp_offset(-child_fp_neg)).unwrap();
                writeln!(
                    self.code,
                    "    JAL [FP+0], {}",
                    fp_offset(layout.target_offset)
                )
                .unwrap();
                writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
                if !layout.has_sret {
                    if let Some(d_place) = dst {
                        let w = self.mir.types.width_trits(layout.return_type);
                        if w > 0 {
                            let d = self.resolve_place_addr(func, *d_place, 0, 0);
                            let s = fp_offset(-(child_fp_neg - 54));
                            writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                        }
                    }
                }
            }
            MirStmt::Call {
                dst,
                func: callee_id,
                args,
            } => {
                let callee = &self.mir.funcs[callee_id.0];
                let child_fp_neg = frame_locals + callee.io_size;
                // 0. Guard-aware continuous stack probe across frame_locals + child interface (§7).
                let first_probe = probed_to + GUARD_TRITS;
                if child_fp_neg >= first_probe {
                    self.emit_stack_probe_range(first_probe, child_fp_neg);
                }
                // 1. Store caller's FP into callee's `[child_FP + 27]` slot.
                writeln!(self.code, "    GETFP {}", fp_offset(-(child_fp_neg - 27))).unwrap();
                // 2. Write hidden `sret` destination address into `[child_FP + 54]` if composite return.
                if callee.has_sret {
                    let sret_dst = dst.expect("composite call requires sret destination");
                    let slot_addr = fp_offset(-(child_fp_neg - 54));
                    self.emit_addr_of(func, &slot_addr, sret_dst);
                }
                // 3. Populate explicit arguments (scalars by value, composites/`var` by 27T address).
                for (arg, param) in args.iter().zip(&callee.params) {
                    let d_slot = fp_offset(-(child_fp_neg - param.fp_offset));
                    match arg {
                        CallArg::ByValue(arg_place) => {
                            let w = self.mir.types.width_trits(param.ty);
                            if w > 0 {
                                let s = self.resolve_place_addr(func, *arg_place, 0, 0);
                                writeln!(self.code, "    COPY {d_slot}, {s}, {w}").unwrap();
                            }
                        }
                        CallArg::ByAddr(arg_place) => {
                            self.emit_addr_of(func, &d_slot, *arg_place);
                        }
                    }
                }
                // 4. Switch FP to child frame, JAL, then restore caller FP from `[[FP+27]]`.
                writeln!(self.code, "    SETFP {}", fp_offset(-child_fp_neg)).unwrap();
                writeln!(self.code, "    JAL [FP+0], __fn_{}", callee.symbol).unwrap();
                writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
                // 5. Copy native scalar return value from `[child_FP + 54]` to destination if needed.
                if !callee.has_sret {
                    if let Some(d_place) = dst {
                        let w = self.mir.types.width_trits(callee.return_type);
                        if w > 0 {
                            let d = self.resolve_place_addr(func, *d_place, 0, 0);
                            let s = fp_offset(-(child_fp_neg - 54));
                            writeln!(self.code, "    COPY {d}, {s}, {w}").unwrap();
                        }
                    }
                }
            }
        }
    }

    fn emit_binary(&mut self, func: &MirFunc, dst: Place, op: BinaryOp, lhs: Place, rhs: Place) {
        let d = self.resolve_place_addr(func, dst, 0, 0);
        let l = self.resolve_place_addr(func, lhs, 0, 1);
        let r = self.resolve_place_addr(func, rhs, 0, 2);
        let ty = lhs.ty;
        let w = self.mir.types.width_trits(ty);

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

    fn emit_term(&mut self, func: &MirFunc, term: &MirTerm, next_bb: Option<BlockId>) {
        match term {
            MirTerm::Goto(bb) => {
                if next_bb != Some(*bb) {
                    writeln!(self.code, "    JMP __fn_{}_bb{}", func.symbol, bb.0).unwrap();
                }
            }
            MirTerm::BranchBool {
                cond,
                true_bb,
                false_bb,
            } => {
                let c = self.resolve_place_addr(func, *cond, 0, 0);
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
                let s = self.resolve_place_addr(func, *scrutinee, 0, 0);
                writeln!(
                    self.code,
                    "    BR3 {s}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, neg_bb.0, func.symbol, zero_bb.0, func.symbol, pos_bb.0
                )
                .unwrap();
            }
            MirTerm::BranchCmp {
                lhs,
                rhs,
                lt_bb,
                eq_bb,
                gt_bb,
            } => {
                let l = self.resolve_place_addr(func, *lhs, 0, 0);
                let r = self.resolve_place_addr(func, *rhs, 0, 1);
                let w = self.mir.types.width_trits(lhs.ty);
                writeln!(
                    self.code,
                    "    BRCMP.{w} {l}, {r}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, lt_bb.0, func.symbol, eq_bb.0, func.symbol, gt_bb.0
                )
                .unwrap();
            }
            MirTerm::BranchSign {
                src,
                lt_bb,
                eq_bb,
                gt_bb,
            } => {
                let s = self.resolve_place_addr(func, *src, 0, 0);
                let w = self.mir.types.width_trits(src.ty);
                writeln!(
                    self.code,
                    "    BRS.{w} {s}, __fn_{}_bb{}, __fn_{}_bb{}, __fn_{}_bb{}",
                    func.symbol, lt_bb.0, func.symbol, eq_bb.0, func.symbol, gt_bb.0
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
