use std::io::Write;

use crate::core::{decode_balanced_int, trit_chars};

use super::super::report::exec_number;
use super::super::symbols::SymbolVar;
use super::render::{format_instruction, format_typed_value, render_source_list};
use super::session::DebugSession;

impl DebugSession {
    pub(super) fn resolve_addr_expr(&self, expr: &str) -> Result<(i64, Option<SymbolVar>), String> {
        let e = expr.trim();
        if e.is_empty() {
            return Err("empty address expression".into());
        }
        if let Ok(addr) = e.parse::<i64>() {
            return Ok((addr, None));
        }
        let (pc, fp) = self.active_pc_fp();
        if e == "FP" {
            return Ok((fp, None));
        }
        if let Some(off_str) = e.strip_prefix("FP+")
            && let Ok(off) = off_str.parse::<i64>()
        {
            return Ok((fp + off, None));
        }
        if let Some(off_str) = e.strip_prefix("FP-")
            && let Ok(off) = off_str.parse::<i64>()
        {
            return Ok((fp - off, None));
        }
        if e == "PC" {
            return Ok((pc, None));
        }
        if let Some(off_str) = e.strip_prefix("PC+")
            && let Ok(off) = off_str.parse::<i64>()
        {
            return Ok((pc + off, None));
        }
        if let Some(off_str) = e.strip_prefix("PC-")
            && let Ok(off) = off_str.parse::<i64>()
        {
            return Ok((pc - off, None));
        }
        if let Some(sym) = &self.symbols
            && let Some((fn_name, _)) = sym.resolve_function(pc)
            && let Some(var) = sym.vars_for_func(fn_name).iter().find(|v| v.name == e)
        {
            let slot_addr = fp + var.fp_offset;
            return Ok((slot_addr, Some(var.clone())));
        }
        Err(format!("cannot resolve '{e}'"))
    }

    pub(super) fn cmd_backtrace(&self, out: &mut dyn Write) -> std::io::Result<()> {
        let frames = self.vm.controller_backtrace(self.active_cid, 64);
        if frames.is_empty() {
            return writeln!(out, "(no backtrace frames)");
        }
        for (depth, f) in frames.iter().enumerate() {
            if let Some(loc) = self
                .symbols
                .as_ref()
                .and_then(|s| s.format_location(f.sym_pc))
            {
                writeln!(out, "  #{depth}: PC={} FP={} ({loc})", f.pc, f.fp)?;
            } else {
                writeln!(out, "  #{depth}: PC={} FP={}", f.pc, f.fp)?;
            }
        }
        Ok(())
    }

    pub(super) fn cmd_regs(&self, out: &mut dyn Write) -> std::io::Result<()> {
        let c = &self.vm.controllers()[self.active_cid];
        let state = c.exec_state();
        writeln!(
            out,
            "Thread {}  EXEC={} ({state:?})  PC={}  FP={}  Steps={}",
            c.id(),
            exec_number(state),
            c.pc(),
            c.fp(),
            self.vm.executed_steps()
        )?;
        if let Some(loc) = self
            .symbols
            .as_ref()
            .and_then(|s| s.format_location(c.pc()))
        {
            writeln!(out, "Location: {loc}")?;
        }
        Ok(())
    }

    pub(super) fn cmd_threads(&self, out: &mut dyn Write) -> std::io::Result<()> {
        for (idx, c) in self.vm.controllers().iter().enumerate() {
            let marker = if idx == self.active_cid { '*' } else { ' ' };
            writeln!(
                out,
                "{marker} {} PC={} FP={} ({:?})",
                c.id(),
                c.pc(),
                c.fp(),
                c.exec_state()
            )?;
        }
        Ok(())
    }

    pub(super) fn cmd_select_thread(
        &mut self,
        arg: &str,
        out: &mut dyn Write,
    ) -> std::io::Result<()> {
        let Ok(id) = arg.parse::<usize>() else {
            return writeln!(out, "usage: thread <id>");
        };
        if id >= self.vm.controllers().len() {
            return writeln!(out, "thread {id} out of range");
        }
        self.active_cid = id;
        self.print_banner(out)
    }

    pub(super) fn cmd_locals(&self, out: &mut dyn Write) -> std::io::Result<()> {
        let (pc, fp) = self.active_pc_fp();
        let Some(sym) = &self.symbols else {
            return writeln!(out, "(no symbol map loaded)");
        };
        let Some((fn_label, _)) = sym.resolve_function(pc) else {
            return writeln!(out, "(unknown function at PC={pc})");
        };
        let vars = sym.vars_for_func(fn_label);
        if vars.is_empty() {
            return writeln!(out, "(no locals for {fn_label})");
        }
        for v in vars {
            let val = format_typed_value(
                &self.vm,
                fp + v.fp_offset,
                v.width_trits,
                v.indirect,
                &v.type_name,
            );
            let kind = if v.fp_offset >= 0 { "param" } else { "local" };
            writeln!(out, "  [{kind}] {}: {} = {val}", v.name, v.type_name)?;
        }
        Ok(())
    }

    pub(super) fn cmd_print(&self, arg: &str, out: &mut dyn Write) -> std::io::Result<()> {
        let expr = arg.trim();
        if expr.is_empty() {
            return writeln!(out, "usage: p <var | *addr_expr | addr_expr>");
        }
        if let Some(inner) = expr.strip_prefix('*') {
            let (addr, var_opt) = match self.resolve_addr_expr(inner) {
                Ok(v) => v,
                Err(e) => return writeln!(out, "{e}"),
            };
            let ptr_slot = if var_opt.as_ref().is_some_and(|v| v.indirect) {
                let Ok(t) = self.vm.inspect_memory(i128::from(addr), 27) else {
                    return writeln!(out, "<unmapped>");
                };
                match decode_balanced_int(&t)
                    .ok()
                    .and_then(|v| i64::try_from(v).ok())
                {
                    Some(v) => v,
                    None => return writeln!(out, "<invalid ptr>"),
                }
            } else {
                addr
            };
            let Ok(target_trits) = self.vm.inspect_memory(i128::from(ptr_slot), 27) else {
                return writeln!(out, "<unmapped ptr {ptr_slot}>");
            };
            let Ok(target_addr) = decode_balanced_int(&target_trits).and_then(|v| {
                i64::try_from(v).map_err(|_| crate::core::CoreError::IntegerOutOfRange)
            }) else {
                return writeln!(out, "<invalid target addr>");
            };
            let val = format_typed_value(&self.vm, target_addr, 27, false, "i27");
            return writeln!(out, "{expr} (@ {target_addr}) = {val}");
        }
        match self.resolve_addr_expr(expr) {
            Ok((addr, Some(var))) => {
                let val = format_typed_value(
                    &self.vm,
                    addr,
                    var.width_trits,
                    var.indirect,
                    &var.type_name,
                );
                writeln!(out, "{} : {} = {val}", var.name, var.type_name)
            }
            Ok((addr, None)) => {
                let val = format_typed_value(&self.vm, addr, 27, false, "i27");
                writeln!(out, "[{addr}] = {val}")
            }
            Err(e) => writeln!(out, "{e}"),
        }
    }

    pub(super) fn cmd_examine(
        &self,
        count_str: &str,
        arg: &str,
        out: &mut dyn Write,
    ) -> std::io::Result<()> {
        let count = if count_str.is_empty() {
            1usize
        } else if let Ok(n) = count_str.parse::<usize>()
            && n > 0
        {
            n
        } else {
            return writeln!(out, "invalid examine count '/{count_str}'");
        };
        let (addr, _) = match self.resolve_addr_expr(arg) {
            Ok(v) => v,
            Err(e) => return writeln!(out, "{e}"),
        };
        for i in 0..count {
            let cur = addr + (i as i64) * 27;
            match self.vm.inspect_memory(i128::from(cur), 27) {
                Ok(trits) => {
                    let seq: String = trit_chars(&trits).collect();
                    let val_s = decode_balanced_int(&trits)
                        .map_or_else(|_| "?".to_string(), |v| v.to_string());
                    writeln!(out, "  [{cur}]: {val_s:>15}  ({seq})")?;
                }
                Err(e) => {
                    writeln!(out, "  [{cur}]: <{e}>")?;
                    break;
                }
            }
        }
        Ok(())
    }

    pub(super) fn cmd_list_source(&self, arg: &str, out: &mut dyn Write) -> std::io::Result<()> {
        let (pc, _) = self.active_pc_fp();
        let cur_src = self.symbols.as_ref().and_then(|s| s.resolve_source(pc));
        let (file, center, cur_line): (String, u32, Option<u32>) = if arg.is_empty() {
            let Some((f, ln)) = cur_src else {
                return writeln!(out, "(no source location at PC={pc})");
            };
            (f.to_string(), ln, Some(ln))
        } else if let Ok(ln) = arg.parse::<u32>() {
            let Some((f, cur_ln)) = cur_src else {
                return writeln!(out, "(no active source file; use `list <file>:<line>`)");
            };
            (f.to_string(), ln, Some(cur_ln))
        } else if let Some((f, ln_str)) = arg.rsplit_once(':')
            && let Ok(ln) = ln_str.parse::<u32>()
        {
            let resolved_file = self
                .symbols
                .as_ref()
                .and_then(|s| s.resolve_source_pc(f, ln))
                .map_or_else(|| f.to_string(), |(_, rf, _)| rf);
            let cur_ln = cur_src.and_then(|(cf, cl)| (cf == resolved_file).then_some(cl));
            (resolved_file, ln, cur_ln)
        } else {
            return writeln!(out, "usage: list [file:line | line]");
        };
        render_source_list(&file, center, 5, cur_line, out)
    }

    pub(super) fn cmd_disas(&self, arg: &str, out: &mut dyn Write) -> std::io::Result<()> {
        let count = if arg.is_empty() {
            10usize
        } else if let Ok(n) = arg.parse::<usize>()
            && n > 0
        {
            n
        } else {
            return writeln!(out, "usage: disas [count]");
        };
        let (mut pc, _) = self.active_pc_fp();
        for _ in 0..count {
            let Some((inst, len)) = self.vm.decode_instruction_at(pc) else {
                writeln!(out, "{pc:>8}: <unmapped or invalid instruction>")?;
                break;
            };
            let text = format_instruction(pc, &inst, len, self.symbols.as_ref());
            writeln!(out, "{text}")?;
            pc += len as i64;
        }
        Ok(())
    }
}
