use std::fmt::Write;

use btvm::core::H;

use crate::mir::*;
use crate::types::{Type, TypeRegistry};

use super::{
    CODEGEN_SCRATCH_TRITS, Emitter, GUARD_TRITS, TOTAL_STACK_TRITS, dyna_iat::DynaImportPlan,
    fp_offset,
};

impl<'a> Emitter<'a> {
    pub(crate) fn emit_crt0_with_plan(
        &mut self,
        tlib_init_hooks: &[String],
        dyna_plan: &DynaImportPlan,
    ) {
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

        let _ = dyna_plan;
        // Bootstrap runtime metadata headers, static `.tlib` init hooks, and global initializers.

        for hook in tlib_init_hooks {
            writeln!(self.code, "    GETFP [FP-27]").unwrap();
            writeln!(self.code, "    SETFP [FP-54]").unwrap();
            writeln!(self.code, "    JAL [FP+0], {hook}").unwrap();
            writeln!(self.code, "    SETFP [[FP+27]]").unwrap();
        }

        if let Some(init_fn) = self.mir.funcs.iter().find(|f| f.symbol == "__init_globals") {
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

    pub(super) fn scratch_rel(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 1))
    }

    pub(super) fn scratch_ord(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 2))
    }

    pub(super) fn scratch_w27(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 29))
    }

    pub(super) fn scratch_w27_plus(&self, func: &MirFunc, delta: i64) -> String {
        fp_offset(-(func.locals_trits + 29 - delta))
    }

    pub(super) fn scratch_const(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 56))
    }

    pub(super) fn scratch_addr(&self, func: &MirFunc, slot: usize) -> String {
        debug_assert!(slot < 5);
        let neg = func.locals_trits + 83 + (slot as i64) * 27;
        fp_offset(-neg)
    }

    pub(super) fn scratch_loop(&self, func: &MirFunc) -> String {
        fp_offset(-(func.locals_trits + 218))
    }

    pub(super) fn resolve_place_addr(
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
                if self.mir.globals[idx]
                    .extern_link
                    .as_ref()
                    .is_some_and(|e| e.dyna_dep.is_some())
                {
                    let got_slot = format!("[__got_g_{idx}]");
                    return self.indirect_ptr_with_offset(func, &got_slot, total_off, slot);
                }
                let label = self.global_label(idx);
                if total_off == 0 {
                    format!("[{label}]")
                } else if total_off > 0 {
                    format!("[{label}+{total_off}]")
                } else {
                    format!("[{label}{total_off}]")
                }
            }
            PlaceRoot::IndirectParam(idx) => {
                let ptr_slot = fp_offset(func.params[idx].fp_offset);
                self.indirect_ptr_with_offset(func, &ptr_slot, total_off, slot)
            }
            PlaceRoot::SretPtr => self.indirect_ptr_with_offset(func, "[FP+54]", total_off, slot),
        }
    }

    pub(super) fn indirect_ptr_with_offset(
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

    pub(super) fn emit_addr_of(&mut self, func: &MirFunc, dst_27t: &str, place: Place) {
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
                if self.mir.globals[idx]
                    .extern_link
                    .as_ref()
                    .is_some_and(|e| e.dyna_dep.is_some())
                {
                    let got_slot = format!("[__got_g_{idx}]");
                    if total_off == 0 {
                        writeln!(self.code, "    COPY {dst_27t}, {got_slot}, 27").unwrap();
                    } else {
                        writeln!(self.code, "    FILL.27 {t_const}, {total_off}, 1").unwrap();
                        writeln!(self.code, "    ADD.27 {dst_27t}, {got_slot}, {t_const}, 1")
                            .unwrap();
                    }
                    return;
                }
                let label = self.global_label(idx);
                if total_off == 0 {
                    writeln!(self.code, "    FILL.27 {dst_27t}, {label}, 1").unwrap();
                } else if total_off > 0 {
                    writeln!(self.code, "    FILL.27 {dst_27t}, {label}+{total_off}, 1").unwrap();
                } else {
                    writeln!(self.code, "    FILL.27 {dst_27t}, {label}{total_off}, 1").unwrap();
                }
            }
        }
    }

    pub(super) fn emit_stack_probe_range(&mut self, start_neg: i64, end_neg: i64) {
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

    pub(crate) fn emit_func(&mut self, func: &MirFunc) {
        if func.source_line > 0 {
            if let Some(ref file) = func.source_file {
                writeln!(self.code, "; {}:{}", file, func.source_line).unwrap();
            } else {
                writeln!(self.code, "; line {}", func.source_line).unwrap();
            }
        }
        writeln!(self.code, "__fn_{}:", func.symbol).unwrap();
        emit_debug_var_comments(&mut self.code, &self.mir.types, func);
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

    pub(super) fn syscall_words(&self, func: &MirFunc, buf: Place) -> [String; 5] {
        let PlaceRoot::Local(id) = buf.root else {
            unreachable!("syscall buffer is a frame local")
        };
        let start = buf.offset_trits - func.locals[id.0].fp_neg_offset;
        std::array::from_fn(|i| fp_offset(start + (i as i64) * 27))
    }
}

fn emit_debug_var_comments(code: &mut String, types: &TypeRegistry, func: &MirFunc) {
    let valid_name = |name: &str| -> bool {
        !name.is_empty()
            && name != "_"
            && !name.starts_with("__")
            && !name.chars().any(char::is_whitespace)
    };
    for p in &func.params {
        let w = types.width_trits(p.ty);
        if w == 0 || !valid_name(&p.name) {
            continue;
        }
        let ty_name = debug_type_name(types, p.ty);
        writeln!(
            code,
            "; var {} {} {} {} {}",
            p.name,
            p.fp_offset,
            w,
            u8::from(p.is_indirect),
            ty_name
        )
        .unwrap();
    }
    for l in &func.locals {
        let w = types.width_trits(l.ty);
        if w == 0 || !valid_name(&l.name) {
            continue;
        }
        let ty_name = debug_type_name(types, l.ty);
        writeln!(
            code,
            "; var {} {} {} 0 {}",
            l.name, -l.fp_neg_offset, w, ty_name
        )
        .unwrap();
    }
}

fn debug_type_name(types: &TypeRegistry, ty: Type) -> String {
    match ty {
        Type::Ptr(id) => {
            let p = types.ptr_def(id);
            let mut s = if p.is_var {
                format!("*var_{}", debug_type_name(types, p.elem))
            } else {
                format!("*{}", debug_type_name(types, p.elem))
            };
            if p.nullable {
                s.push('?');
            }
            s
        }
        Type::Slice(id) => format!("[]{}", debug_type_name(types, types.slice_def(id).elem)),
        Type::List(id) => format!("list<{}>", debug_type_name(types, types.lists[id.0].elem)),
        Type::Vec(id) => {
            let v = types.vec_def(id);
            format!("vec<{},{}>", debug_type_name(types, v.elem), v.len)
        }
        Type::Struct(id) => types.structs[id.0].name.replace(' ', "_"),
        Type::Enum(id) => types.enums[id.0].name.replace(' ', "_"),
        _ => types.type_name(ty).replace(' ', "_"),
    }
}
