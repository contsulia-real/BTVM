use std::collections::HashMap;
use std::io::{self, Write};

use crate::core::{decode_balanced_int, trit_chars};
use crate::vm::{ExecState, ExecutionProfile, Fault, FaultDetail, Vm};

use super::symbols::SymbolMap;

const DEFAULT_BACKTRACE_LIMIT: usize = 64;

pub(super) fn exec_number(state: ExecState) -> &'static str {
    match state {
        ExecState::Faulted => "-1",
        ExecState::Halted => "0",
        ExecState::Running => "+1",
    }
}

fn format_pc_location(pc: i64, vm: Option<&Vm>, symbols: Option<&SymbolMap>) -> Option<String> {
    if let Some((lib_label, export)) = vm.and_then(|vm| vm.resolve_dyna_pc(pc)) {
        return Some(match export {
            Some((name, 0)) => format!("{name} [{lib_label}]"),
            Some((name, off)) => format!("{name}+{off} [{lib_label}]"),
            None => lib_label,
        });
    }
    symbols.and_then(|sym| sym.format_location(pc))
}

pub(super) fn write_fault(
    out: &mut dyn Write,
    fault: &Fault,
    vm: Option<&Vm>,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    write!(out, "Fault={:?} at PC={}", fault.kind, fault.pc)?;
    if let Some(loc) = format_pc_location(fault.pc, vm, symbols) {
        write!(out, " ({loc})")?;
    }
    match fault.detail {
        Some(FaultDetail::Address(value)) => write!(out, " address={value}"),
        Some(FaultDetail::ElementIndex(value)) => write!(out, " element index={value}"),
        Some(FaultDetail::TrapCode(value)) => write!(out, " trap code={value}"),
        None => Ok(()),
    }
}

fn write_backtrace(
    out: &mut dyn Write,
    vm: &Vm,
    controller_idx: usize,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    let frames = vm.controller_backtrace(controller_idx, DEFAULT_BACKTRACE_LIMIT);
    if frames.is_empty() {
        return Ok(());
    }
    writeln!(out, "Backtrace:")?;
    for (depth, frame) in frames.iter().enumerate() {
        if let Some(loc) = format_pc_location(frame.sym_pc, Some(vm), symbols) {
            writeln!(out, "  #{depth}: PC={} ({loc})", frame.pc)?;
        } else {
            writeln!(out, "  #{depth}: PC={}", frame.pc)?;
        }
    }
    Ok(())
}

pub(super) fn write_diagnostics(
    out: &mut dyn Write,
    vm: &Vm,
    state: ExecState,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    writeln!(out, "PC={}", vm.pc())?;
    writeln!(out, "EXEC={} ({state:?})", exec_number(state))?;
    if let Some(code) = vm.exit_code() {
        writeln!(out, "ExitCode={code}")?;
    }
    if let Some(fault) = vm.fault() {
        write_fault(out, fault, Some(vm), symbols)?;
        writeln!(out)?;
        if vm.controllers().len() == 1 {
            write_backtrace(out, vm, 0, symbols)?;
        }
    }
    if vm.controllers().len() > 1 {
        for (idx, controller) in vm.controllers().iter().enumerate() {
            let state = controller.exec_state();
            write!(
                out,
                "Controller {}: PC={} EXEC={} ({state:?})",
                controller.id(),
                controller.pc(),
                exec_number(state)
            )?;
            if let Some(fault) = controller.fault() {
                write!(out, " ")?;
                write_fault(out, fault, Some(vm), symbols)?;
            }
            writeln!(out)?;
            if controller.fault().is_some() {
                write_backtrace(out, vm, idx, symbols)?;
            }
        }
    }
    Ok(())
}

pub(super) fn write_profile(
    out: &mut dyn Write,
    vm: &Vm,
    prof: &ExecutionProfile,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    writeln!(
        out,
        "Profile: instructions={}, syscalls={}, controllers={}, schedule={:?}, parallel_batches={}, single_parallel_runs={}",
        prof.total_instructions,
        vm.syscalls_executed(),
        vm.controllers().len(),
        vm.schedule_mode(),
        vm.parallel_batches_executed(),
        vm.single_instruction_parallel_runs()
    )?;
    if prof.total_instructions > 0 {
        writeln!(out, "Top opcodes:")?;
        for (opcode, count) in prof.top_opcodes(10) {
            let pct = (count as f64) * 100.0 / (prof.total_instructions as f64);
            writeln!(out, "  {}: {count} ({pct:.1}%)", opcode.spec().mnemonic)?;
        }
        if let Some(sym) = symbols {
            let mut func_counts: HashMap<&str, u64> = HashMap::new();
            for (&pc, &cnt) in &prof.pc_counts {
                let name = sym.resolve_function(pc).map_or("<unknown>", |(n, _)| n);
                *func_counts.entry(name).or_insert(0) += cnt;
            }
            let mut funcs: Vec<(&str, u64)> = func_counts.into_iter().collect();
            funcs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            funcs.truncate(10);
            writeln!(out, "Top functions:")?;
            for (name, count) in funcs {
                let pct = (count as f64) * 100.0 / (prof.total_instructions as f64);
                writeln!(out, "  {name}: {count} ({pct:.1}%)")?;
            }
        }
        writeln!(out, "Top PCs:")?;
        for (pc, count) in prof.top_pcs(10) {
            let pct = (count as f64) * 100.0 / (prof.total_instructions as f64);
            if let Some(loc) = format_pc_location(pc, Some(vm), symbols) {
                writeln!(out, "  PC {pc} ({loc}): {count} ({pct:.1}%)")?;
            } else {
                writeln!(out, "  PC {pc}: {count} ({pct:.1}%)")?;
            }
        }
    }
    Ok(())
}

pub(super) fn write_trace(
    out: &mut dyn Write,
    vm: &Vm,
    symbols: Option<&SymbolMap>,
) -> io::Result<()> {
    let events = vm.trace_events();
    writeln!(
        out,
        "Trace (showing {} of {} instructions):",
        events.len(),
        vm.trace_total()
    )?;
    for ev in events {
        if let Some(loc) = format_pc_location(ev.pc, Some(vm), symbols) {
            writeln!(
                out,
                "  [{}] C{} PC={} ({loc}) {}",
                ev.step,
                ev.controller_id,
                ev.pc,
                ev.opcode.spec().mnemonic
            )?;
        } else {
            writeln!(
                out,
                "  [{}] C{} PC={} {}",
                ev.step,
                ev.controller_id,
                ev.pc,
                ev.opcode.spec().mnemonic
            )?;
        }
    }
    Ok(())
}

pub(super) fn write_memory_view(
    out: &mut dyn Write,
    err: Option<&mut dyn Write>,
    vm: &Vm,
    address: i128,
    length: usize,
) -> io::Result<bool> {
    match vm.inspect_memory(address, length) {
        Ok(trits) => {
            let end = address + length as i128 - 1;
            let sequence: String = trit_chars(&trits).collect();
            write!(out, "Memory [{address}..={end}]: {sequence}")?;
            if let Ok(value) = decode_balanced_int(&trits) {
                write!(out, " (value={value})")?;
            }
            writeln!(out)?;
            Ok(true)
        }
        Err(error) => {
            if let Some(target) = err {
                writeln!(target, "btvm: --memory {address}:{length}: {error}")?;
            } else {
                writeln!(out, "btvm: --memory {address}:{length}: {error}")?;
            }
            Ok(false)
        }
    }
}
