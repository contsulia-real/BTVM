use std::collections::VecDeque;
use std::io::{BufRead, Write};

use crate::core::decode_balanced_int;
use crate::isa::Opcode;
use crate::vm::{ExecState, Vm};

use super::super::SharedBuffer;
use super::super::report::write_fault;
use super::super::symbols::SymbolMap;

const DEBUG_HELP: &str = "\
Debugger commands:
  c | continue                  Continue until next breakpoint, watchpoint, halt, or fault
  si | stepi [N]                Step N instructions (default 1)
  ni | nexti                    Step 1 instruction, stepping over JAL calls
  s | step                      Step to next source line (stepping into calls)
  n | next                      Step to next source line (stepping over calls)
  fin | finish                  Run until current function returns to caller
  b | break <pc|sym|file:ln|ln> Set breakpoint
  bl | info breakpoints         List breakpoints and watchpoints
  d | delete <id>               Delete breakpoint or watchpoint by id
  watch <addr_expr> [width]     Watch memory region (addr, FP+off, or local var) for changes
  bt | backtrace                Print call stack backtrace
  regs | info registers         Print active thread registers & execution counters
  threads                       List all VM controllers/threads
  thread <id>                   Select active controller/thread id
  locals | info locals          Print parameters & local variables in current frame
  p | print <var|*addr|addr>    Print variable or 27T memory value
  x[/N] <addr_expr>             Inspect N words (default 1) or trits from address expression
  l | list [file:line | line]   List source lines around current PC or target
  disas [count]                 Disassemble instructions from current PC (default 10)
  h | help                      Show this help
  q | quit                      Quit debugger
";

#[derive(Clone, Debug)]
struct Breakpoint {
    id: usize,
    pc: i64,
    label: String,
}

#[derive(Clone, Debug)]
struct Watchpoint {
    id: usize,
    addr: i64,
    width: usize,
    expr: String,
    last_trits: Vec<crate::core::Trit>,
}

enum StepStop {
    Done,
    Breakpoint(usize, i64, String),
    Watchpoint(usize, i64, String),
    Finished,
}

pub(super) struct DebugSession {
    pub(super) vm: Vm,
    pub(super) symbols: Option<SymbolMap>,
    guest_out: SharedBuffer,
    guest_err: SharedBuffer,
    out_cursor: usize,
    err_cursor: usize,
    pub(super) active_cid: usize,
    next_id: usize,
    breakpoints: Vec<Breakpoint>,
    watchpoints: Vec<Watchpoint>,
    last_repeatable: Option<String>,
}

impl DebugSession {
    pub(super) fn new(
        vm: Vm,
        symbols: Option<SymbolMap>,
        guest_out: SharedBuffer,
        guest_err: SharedBuffer,
    ) -> Self {
        Self {
            vm,
            symbols,
            guest_out,
            guest_err,
            out_cursor: 0,
            err_cursor: 0,
            active_cid: 0,
            next_id: 1,
            breakpoints: Vec::new(),
            watchpoints: Vec::new(),
            last_repeatable: None,
        }
    }

    pub(super) fn run<R: BufRead>(
        &mut self,
        initial_cmds: &[String],
        input: &mut R,
        out: &mut dyn Write,
        interactive: bool,
    ) -> Result<i32, String> {
        let mut queue: VecDeque<String> = initial_cmds.iter().cloned().collect();
        self.print_banner(out).map_err(|e| e.to_string())?;

        loop {
            if interactive && queue.is_empty() {
                write!(out, "(btvm) ").map_err(|e| e.to_string())?;
                out.flush().map_err(|e| e.to_string())?;
            }
            let raw_line = if let Some(cmd) = queue.pop_front() {
                cmd
            } else {
                let mut buf = String::new();
                let n = input.read_line(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                buf
            };

            let trimmed = raw_line.trim();
            let effective = if trimmed.is_empty() {
                let Some(prev) = self.last_repeatable.clone() else {
                    continue;
                };
                prev
            } else {
                trimmed.to_string()
            };

            if self.dispatch(&effective, out).map_err(|e| e.to_string())? {
                break;
            }
        }

        self.flush_guest_output(out).map_err(|e| e.to_string())?;
        Ok(i32::from(self.vm.any_faulted()))
    }

    pub(super) fn print_banner(&self, out: &mut dyn Write) -> std::io::Result<()> {
        let ctrl = &self.vm.controllers()[self.active_cid];
        let pc = ctrl.pc();
        if let Some(loc) = self.symbols.as_ref().and_then(|s| s.format_location(pc)) {
            writeln!(out, "Stopped at PC={pc} ({loc})")
        } else {
            writeln!(out, "Stopped at PC={pc}")
        }
    }

    fn flush_guest_output(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        {
            let guard = self.guest_out.0.lock().unwrap();
            if self.out_cursor < guard.len() {
                out.write_all(&guard[self.out_cursor..])?;
                if !guard[self.out_cursor..].ends_with(b"\n") {
                    writeln!(out)?;
                }
                self.out_cursor = guard.len();
            }
        }
        {
            let guard = self.guest_err.0.lock().unwrap();
            if self.err_cursor < guard.len() {
                out.write_all(&guard[self.err_cursor..])?;
                if !guard[self.err_cursor..].ends_with(b"\n") {
                    writeln!(out)?;
                }
                self.err_cursor = guard.len();
            }
        }
        Ok(())
    }

    pub(super) fn active_pc_fp(&self) -> (i64, i64) {
        let c = &self.vm.controllers()[self.active_cid];
        (c.fault().map_or(c.pc(), |f| f.pc), c.fp())
    }

    fn step_once_checked(&mut self) -> StepStop {
        if !self.vm.step_one() {
            return StepStop::Finished;
        }
        for wp in &mut self.watchpoints {
            if let Ok(cur) = self.vm.inspect_memory(i128::from(wp.addr), wp.width)
                && cur != wp.last_trits
            {
                wp.last_trits = cur;
                return StepStop::Watchpoint(wp.id, wp.addr, wp.expr.clone());
            }
        }
        let (pc, _) = self.active_pc_fp();
        if let Some(bp) = self.breakpoints.iter().find(|bp| bp.pc == pc) {
            return StepStop::Breakpoint(bp.id, bp.pc, bp.label.clone());
        }
        if self.vm.any_faulted() || self.vm.exec_state() != ExecState::Running {
            return StepStop::Finished;
        }
        StepStop::Done
    }

    fn report_stop(&mut self, stop: StepStop, out: &mut dyn Write) -> std::io::Result<()> {
        self.flush_guest_output(out)?;
        match stop {
            StepStop::Done => {
                let (pc, _) = self.active_pc_fp();
                if let Some(loc) = self.symbols.as_ref().and_then(|s| s.format_location(pc)) {
                    writeln!(out, "PC={pc} ({loc})")?;
                } else {
                    writeln!(out, "PC={pc}")?;
                }
            }
            StepStop::Breakpoint(id, pc, label) => {
                if let Some(loc) = self.symbols.as_ref().and_then(|s| s.format_location(pc)) {
                    writeln!(out, "Breakpoint {id} hit ({label}) at PC={pc} ({loc})")?;
                } else {
                    writeln!(out, "Breakpoint {id} hit ({label}) at PC={pc}")?;
                }
            }
            StepStop::Watchpoint(id, addr, expr) => {
                let (pc, _) = self.active_pc_fp();
                writeln!(
                    out,
                    "Watchpoint {id} triggered ({expr} @ {addr}) at PC={pc}"
                )?;
            }
            StepStop::Finished => {
                let state = self.vm.exec_state();
                let pc = self.vm.pc();
                writeln!(
                    out,
                    "Program {state:?} at PC={pc} (steps={})",
                    self.vm.executed_steps()
                )?;
                if let Some(code) = self.vm.exit_code() {
                    writeln!(out, "ExitCode={code}")?;
                }
                if let Some(fault) = self.vm.fault() {
                    write_fault(out, fault, Some(&self.vm), self.symbols.as_ref())?;
                    writeln!(out)?;
                }
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, line: &str, out: &mut dyn Write) -> std::io::Result<bool> {
        let mut parts = line.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();

        match cmd {
            "q" | "quit" | "exit" => return Ok(true),
            "h" | "help" => {
                self.last_repeatable = None;
                out.write_all(DEBUG_HELP.as_bytes())?;
            }
            "c" | "continue" => {
                self.last_repeatable = Some("c".to_string());
                self.cmd_continue(out)?;
            }
            "si" | "stepi" => {
                let count = if rest.is_empty() {
                    1usize
                } else if let Ok(n) = rest.parse::<usize>()
                    && n > 0
                {
                    n
                } else {
                    writeln!(out, "invalid step count '{rest}'")?;
                    return Ok(false);
                };
                self.last_repeatable = Some(format!("si {count}"));
                self.cmd_stepi(count, out)?;
            }
            "ni" | "nexti" => {
                self.last_repeatable = Some("ni".to_string());
                self.cmd_nexti(out)?;
            }
            "s" | "step" => {
                self.last_repeatable = Some("s".to_string());
                self.cmd_step_line(false, out)?;
            }
            "n" | "next" => {
                self.last_repeatable = Some("n".to_string());
                self.cmd_step_line(true, out)?;
            }
            "fin" | "finish" => {
                self.last_repeatable = None;
                self.cmd_finish(out)?;
            }
            "b" | "break" => {
                self.last_repeatable = None;
                self.cmd_break(rest, out)?;
            }
            "bl" => {
                self.last_repeatable = None;
                self.cmd_list_breakpoints(out)?;
            }
            "d" | "delete" => {
                self.last_repeatable = None;
                self.cmd_delete(rest, out)?;
            }
            "watch" => {
                self.last_repeatable = None;
                self.cmd_watch(rest, out)?;
            }
            "bt" | "backtrace" => {
                self.last_repeatable = None;
                self.cmd_backtrace(out)?;
            }
            "regs" => {
                self.last_repeatable = None;
                self.cmd_regs(out)?;
            }
            "threads" => {
                self.last_repeatable = None;
                self.cmd_threads(out)?;
            }
            "thread" => {
                self.last_repeatable = None;
                self.cmd_select_thread(rest, out)?;
            }
            "locals" => {
                self.last_repeatable = None;
                self.cmd_locals(out)?;
            }
            "info" => {
                self.last_repeatable = None;
                match rest {
                    "breakpoints" | "b" => self.cmd_list_breakpoints(out)?,
                    "registers" | "regs" => self.cmd_regs(out)?,
                    "locals" => self.cmd_locals(out)?,
                    "threads" => self.cmd_threads(out)?,
                    _ => writeln!(out, "unknown info subcommand '{rest}'")?,
                }
            }
            "p" | "print" => {
                self.last_repeatable = None;
                self.cmd_print(rest, out)?;
            }
            c if c == "x" || c.starts_with("x/") => {
                self.last_repeatable = None;
                let count_str = c.strip_prefix("x/").unwrap_or("");
                self.cmd_examine(count_str, rest, out)?;
            }
            "l" | "list" => {
                self.last_repeatable = None;
                self.cmd_list_source(rest, out)?;
            }
            "disas" | "disassemble" => {
                self.last_repeatable = None;
                self.cmd_disas(rest, out)?;
            }
            "" => {}
            _ => {
                self.last_repeatable = None;
                writeln!(out, "unknown command '{cmd}' (type 'h' for help)")?;
            }
        }
        Ok(false)
    }

    fn cmd_continue(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        let mut last_stop;
        loop {
            last_stop = self.step_once_checked();
            if !matches!(last_stop, StepStop::Done) {
                break;
            }
        }
        self.report_stop(last_stop, out)
    }

    fn cmd_stepi(&mut self, count: usize, out: &mut dyn Write) -> std::io::Result<()> {
        let mut last_stop = StepStop::Done;
        for _ in 0..count {
            last_stop = self.step_once_checked();
            if !matches!(last_stop, StepStop::Done) {
                break;
            }
        }
        self.report_stop(last_stop, out)
    }

    fn cmd_nexti(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        let (pc, fp) = self.active_pc_fp();
        if let Some((inst, len)) = self.vm.decode_instruction_at(pc)
            && inst.opcode == Opcode::JAL
        {
            let ret_pc = pc + len as i64;
            loop {
                let stop = self.step_once_checked();
                if !matches!(stop, StepStop::Done) {
                    return self.report_stop(stop, out);
                }
                let (cur_pc, cur_fp) = self.active_pc_fp();
                if cur_pc == ret_pc && cur_fp == fp {
                    return self.report_stop(StepStop::Done, out);
                }
            }
        }
        self.cmd_stepi(1, out)
    }

    fn cmd_step_line(&mut self, step_over: bool, out: &mut dyn Write) -> std::io::Result<()> {
        if self.symbols.as_ref().is_none_or(|s| !s.has_source_lines()) {
            writeln!(out, "No source line debug info; use `si` or `ni`.")?;
            return Ok(());
        }
        let (start_pc, start_fp) = self.active_pc_fp();
        let start_src = self
            .symbols
            .as_ref()
            .and_then(|s| s.resolve_source(start_pc))
            .map(|(f, l)| (f.to_string(), l));

        loop {
            let stop = self.step_once_checked();
            if !matches!(stop, StepStop::Done) {
                return self.report_stop(stop, out);
            }
            let (cur_pc, cur_fp) = self.active_pc_fp();
            if step_over && cur_fp < start_fp {
                continue;
            }
            let cur_src = self
                .symbols
                .as_ref()
                .and_then(|s| s.resolve_source(cur_pc))
                .map(|(f, l)| (f.to_string(), l));
            if let Some(ref cur) = cur_src
                && start_src.as_ref() != Some(cur)
            {
                return self.report_stop(StepStop::Done, out);
            }
        }
    }

    fn cmd_finish(&mut self, out: &mut dyn Write) -> std::io::Result<()> {
        let frames = self.vm.controller_backtrace(self.active_cid, 64);
        if frames.len() < 2 {
            writeln!(out, "Already at outermost frame.")?;
            return Ok(());
        }
        let (_, start_fp) = self.active_pc_fp();
        let target_fp = frames[1].fp;
        loop {
            let stop = self.step_once_checked();
            if !matches!(stop, StepStop::Done) {
                return self.report_stop(stop, out);
            }
            let (_, cur_fp) = self.active_pc_fp();
            if cur_fp >= target_fp && cur_fp > start_fp {
                return self.report_stop(StepStop::Done, out);
            }
        }
    }

    fn cmd_break(&mut self, target: &str, out: &mut dyn Write) -> std::io::Result<()> {
        if target.is_empty() {
            writeln!(out, "usage: break <pc | symbol | file:line | line>")?;
            return Ok(());
        }
        let resolved: Option<(i64, String)> = if let Ok(pc) = target.parse::<i64>() {
            Some((pc, format!("PC={pc}")))
        } else if let Ok(line) = target.parse::<u32>() {
            let (cur_pc, _) = self.active_pc_fp();
            self.symbols.as_ref().and_then(|sym| {
                let (cur_file, _) = sym.resolve_source(cur_pc)?;
                let (pc, f, ln) = sym.resolve_source_pc(cur_file, line)?;
                Some((pc, format!("{f}:{ln}")))
            })
        } else if let Some((file, ln_str)) = target.rsplit_once(':')
            && let Ok(ln) = ln_str.parse::<u32>()
        {
            self.symbols
                .as_ref()
                .and_then(|sym| sym.resolve_source_pc(file, ln))
                .map(|(pc, f, actual_ln)| (pc, format!("{f}:{actual_ln}")))
        } else {
            self.symbols
                .as_ref()
                .and_then(|sym| sym.resolve_label_pc(target))
        };

        let Some((pc, label)) = resolved else {
            writeln!(out, "could not resolve breakpoint '{target}'")?;
            return Ok(());
        };
        let id = self.next_id;
        self.next_id += 1;
        self.breakpoints.push(Breakpoint {
            id,
            pc,
            label: label.clone(),
        });
        writeln!(out, "Breakpoint {id} set at PC={pc} ({label})")
    }

    fn cmd_list_breakpoints(&self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.breakpoints.is_empty() && self.watchpoints.is_empty() {
            return writeln!(out, "No active breakpoints or watchpoints.");
        }
        for bp in &self.breakpoints {
            writeln!(out, "  #{}: breakpoint PC={} ({})", bp.id, bp.pc, bp.label)?;
        }
        for wp in &self.watchpoints {
            writeln!(
                out,
                "  #{}: watchpoint {} @ {} ({}T)",
                wp.id, wp.expr, wp.addr, wp.width
            )?;
        }
        Ok(())
    }

    fn cmd_delete(&mut self, arg: &str, out: &mut dyn Write) -> std::io::Result<()> {
        let Ok(id) = arg.parse::<usize>() else {
            return writeln!(out, "usage: delete <id>");
        };
        let bp_len = self.breakpoints.len();
        self.breakpoints.retain(|b| b.id != id);
        let wp_len = self.watchpoints.len();
        self.watchpoints.retain(|w| w.id != id);
        if self.breakpoints.len() < bp_len || self.watchpoints.len() < wp_len {
            writeln!(out, "Deleted #{id}")
        } else {
            writeln!(out, "No breakpoint/watchpoint #{id}")
        }
    }

    fn cmd_watch(&mut self, arg: &str, out: &mut dyn Write) -> std::io::Result<()> {
        let mut parts = arg.split_whitespace();
        let Some(expr) = parts.next() else {
            return writeln!(out, "usage: watch <addr_expr | var> [width_trits]");
        };
        let explicit_width = match parts.next() {
            Some(w) => match w.parse::<usize>() {
                Ok(v) if v > 0 => Some(v),
                _ => return writeln!(out, "invalid watch width '{w}'"),
            },
            None => None,
        };
        let (slot_addr, var_opt) = match self.resolve_addr_expr(expr) {
            Ok(v) => v,
            Err(e) => return writeln!(out, "{e}"),
        };
        let (addr, width) = if let Some(var) = var_opt {
            let actual_addr = if var.indirect {
                let Ok(ptr_trits) = self.vm.inspect_memory(i128::from(slot_addr), 27) else {
                    return writeln!(out, "cannot dereference pointer variable '{expr}'");
                };
                match decode_balanced_int(&ptr_trits).and_then(|v| {
                    i64::try_from(v).map_err(|_| crate::core::CoreError::IntegerOutOfRange)
                }) {
                    Ok(v) => v,
                    Err(e) => return writeln!(out, "invalid pointer '{expr}': {e}"),
                }
            } else {
                slot_addr
            };
            (
                actual_addr,
                explicit_width.unwrap_or(var.width_trits as usize),
            )
        } else {
            (slot_addr, explicit_width.unwrap_or(27))
        };
        let Ok(snapshot) = self.vm.inspect_memory(i128::from(addr), width) else {
            return writeln!(out, "address {addr} ({width}T) is unmapped");
        };
        let id = self.next_id;
        self.next_id += 1;
        self.watchpoints.push(Watchpoint {
            id,
            addr,
            width,
            expr: expr.to_string(),
            last_trits: snapshot,
        });
        writeln!(out, "Watchpoint {id} set on {expr} @ {addr} ({width}T)")
    }
}
