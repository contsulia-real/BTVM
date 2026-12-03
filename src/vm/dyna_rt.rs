use std::collections::BTreeMap;

use crate::core::{H, Width, encode_balanced_i64};
use crate::dyna::{DynaExport, DynaImage, DynaRelocKind};
use crate::host::SysError;
use crate::memory::{AccessKind, Permissions};
use crate::tcim::{self, Control, MemoryAccess};

use super::{ExecState, Vm};

const MAX_DYNA_STRING_BYTES: i64 = 65_536;
const INIT_STACK_TRITS: i64 = 65_536;

#[derive(Clone, Debug)]
pub(super) struct LoadedDynaLib {
    pub(super) key: String,
    pub(super) base_addr: i64,
    pub(super) total_span: i64,
    pub(super) seg_ranges: Vec<(i64, i64)>,
    pub(super) exports: BTreeMap<String, DynaExport>,
    pub(super) fini_abs: Option<i64>,
    pub(super) refcount: usize,
    pub(super) deferred_close: bool,
}

fn read_guest_utf8(vm: &mut Vm, ptr: i64, len: i64) -> Result<String, SysError> {
    if !(1..=MAX_DYNA_STRING_BYTES).contains(&len) {
        return Err(SysError::Einval);
    }
    let trit_len = i128::from(len) * 9;
    vm.memory
        .check_range(i128::from(ptr), trit_len, AccessKind::Read)
        .map_err(|_| SysError::Efault)?;
    let n = usize::try_from(len).map_err(|_| SysError::Enomem)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(n).map_err(|_| SysError::Enomem)?;
    let memory = Vm::exclusive(&mut vm.memory);
    for i in 0..n {
        let v = memory.read_int_exclusive_unchecked(ptr + (i as i64) * 9, Width::W9);
        if !(0..=255).contains(&v) {
            return Err(SysError::Einval);
        }
        bytes.push(v as u8);
    }
    String::from_utf8(bytes).map_err(|_| SysError::Einval)
}

pub(super) fn unmap_seg_ranges(vm: &mut Vm, ranges: &[(i64, i64)]) {
    let memory = Vm::exclusive(&mut vm.memory);
    for &(addr, len) in ranges {
        let _ = memory.unmap_region(addr, len);
    }
    memory.bump_code_epoch();
}

impl Vm {
    pub(super) fn map_and_relocate_dyna(
        &mut self,
        image: &DynaImage,
        total_span: i64,
    ) -> Result<(i64, Vec<(i64, i64)>), SysError> {
        let rw = Permissions {
            read: true,
            write: true,
            exec: false,
        };
        let mut mapped: Vec<(i64, i64)> = Vec::with_capacity(image.segments.len());
        let lib_base = self.memory.find_any_gap(total_span)?;

        {
            let memory = Self::exclusive(&mut self.memory);
            for seg in &image.segments {
                let start = lib_base + seg.rel_addr;
                if let Err(err) = memory.map_region(start, seg.memory_size, rw, true) {
                    for &(m_start, m_len) in &mapped {
                        let _ = memory.unmap_region(m_start, m_len);
                    }
                    return Err(err);
                }
                mapped.push((start, seg.memory_size));
                if !seg.data.is_empty() {
                    memory.write_trits_unchecked(start, &seg.data);
                }
            }

            for rel in &image.relocs {
                let seg = &image.segments[rel.seg_idx as usize];
                let patch_addr = lib_base + seg.rel_addr + rel.offset;
                let target_val = lib_base + rel.target_rel_addr;
                let width = match rel.kind {
                    DynaRelocKind::Abs27 => 27,
                    DynaRelocKind::Abs9 => 9,
                };
                let Ok(encoded) = encode_balanced_i64(target_val, width) else {
                    for &(m_start, m_len) in &mapped {
                        let _ = memory.unmap_region(m_start, m_len);
                    }
                    return Err(SysError::Eoverflow);
                };
                memory.write_trits_unchecked(patch_addr, &encoded);
            }

            for (seg, &(start, len)) in image.segments.iter().zip(&mapped) {
                if let Err(err) = memory.protect_region(start, len, seg.perms) {
                    for &(m_start, m_len) in &mapped {
                        let _ = memory.unmap_region(m_start, m_len);
                    }
                    return Err(err);
                }
            }
            memory.bump_code_epoch();
        }
        Ok((lib_base, mapped))
    }

    pub(super) fn run_dyna_hook_serial(
        &mut self,
        index: usize,
        hook_pc: i64,
    ) -> Result<(), SysError> {
        let rw = Permissions {
            read: true,
            write: true,
            exec: false,
        };
        let stack_base =
            Self::exclusive(&mut self.memory).map_region(0, INIT_STACK_TRITS, rw, false)?;
        let hook_fp = stack_base + INIT_STACK_TRITS - 81;
        {
            let memory = Self::exclusive(&mut self.memory);
            memory
                .write_int_unchecked(hook_fp, Width::W27, -H)
                .expect("-H fits W27");
            memory
                .write_int_unchecked(hook_fp + 27, Width::W27, -H)
                .expect("-H fits W27");
        }

        let saved_pc = self.controllers[index].pc;
        let saved_fp = self.controllers[index].fp;
        let saved_exec = self.controllers[index].exec;
        self.controllers[index].pc = hook_pc;
        self.controllers[index].fp = hook_fp;
        self.controllers[index].exec = ExecState::Running;

        let mut outcome = Ok(());
        loop {
            if self.controllers[index].pc == -H {
                break;
            }
            if self
                .max_steps
                .is_some_and(|limit| self.executed_steps >= limit)
            {
                self.step_limit_reached = true;
                outcome = Err(SysError::Einval);
                break;
            }
            let plan = tcim::plan(
                Self::exclusive(&mut self.memory),
                &mut self.decode_cache,
                &self.controllers,
                index,
                false,
            );
            let Ok(plan) = plan else {
                outcome = Err(SysError::Einval);
                break;
            };
            if matches!(
                plan.control,
                Control::Spawn { .. } | Control::BlockJoin(_) | Control::Halt
            ) {
                outcome = Err(SysError::Einval);
                break;
            }
            if let Control::Syscall { ref req, .. } = plan.control
                && req[0] == 0
            {
                outcome = Err(SysError::Einval);
                break;
            }

            let cid = self.controllers[index].id();
            let writes_exec = plan.writes_exec_region;
            let control = plan.control;
            self.record_execution(cid, plan.pc, plan.opcode);
            plan.commit(MemoryAccess::Exclusive(Self::exclusive(&mut self.memory)));
            if writes_exec {
                Self::exclusive(&mut self.memory).bump_code_epoch();
            }

            match control {
                Control::Continue(next_pc) => self.controllers[index].pc = next_pc,
                Control::SetFp { fp, next_pc } => {
                    self.controllers[index].fp = fp;
                    self.controllers[index].pc = next_pc;
                }
                Control::Syscall {
                    resp_addr,
                    req,
                    next_pc,
                } => {
                    self.execute_syscall(index, resp_addr, req, next_pc);
                }
                Control::Spawn { .. } | Control::BlockJoin(_) | Control::Halt => unreachable!(),
            }
        }

        self.controllers[index].pc = saved_pc;
        self.controllers[index].fp = saved_fp;
        self.controllers[index].exec = saved_exec;
        let _ = Self::exclusive(&mut self.memory).unmap_region(stack_base, INIT_STACK_TRITS);
        outcome
    }

    pub(super) fn sys_dyna_open(
        &mut self,
        index: usize,
        dir_id: i64,
        path_ptr: i64,
        path_len: i64,
        flags: i64,
    ) -> Result<(i64, i64), SysError> {
        if flags != 0 {
            return Err(SysError::Einval);
        }
        let path = read_guest_utf8(self, path_ptr, path_len)?;
        let (canon_key, bytes) = self.host.load_dyna(dir_id, &path)?;
        if let Some(&handle) = self.dyna_by_key.get(&canon_key)
            && let Some(lib) = self.dyna_libs.get_mut(&handle)
            && !lib.deferred_close
        {
            lib.refcount += 1;
            return Ok((handle, 0));
        }

        if self.opening_dyna_keys.contains(&canon_key) {
            return Err(SysError::Einval);
        }
        let image = DynaImage::from_bytes(&bytes).map_err(|_| SysError::Einval)?;
        let total_span = image.validate().map_err(|_| SysError::Einval)?;
        let (lib_base, seg_ranges) = self.map_and_relocate_dyna(&image, total_span)?;

        if let Some(init) = image.init {
            let init_seg = &image.segments[init.seg_idx as usize];
            let init_abs = lib_base + init_seg.rel_addr + init.offset;
            self.opening_dyna_keys.insert(canon_key.clone());
            let hook_res = self.run_dyna_hook_serial(index, init_abs);
            self.opening_dyna_keys.remove(&canon_key);
            if let Err(err) = hook_res {
                unmap_seg_ranges(self, &seg_ranges);
                return Err(err);
            }
        }

        let fini_abs = image.fini.map(|f| {
            let fseg = &image.segments[f.seg_idx as usize];
            lib_base + fseg.rel_addr + f.offset
        });
        let exports = image
            .exports
            .into_iter()
            .map(|e| (e.name.clone(), e))
            .collect();

        let handle = self.next_dyna_handle;
        if handle > H - 1 {
            unmap_seg_ranges(self, &seg_ranges);
            return Err(SysError::Enomem);
        }
        self.next_dyna_handle += 1;
        self.dyna_by_key.insert(canon_key.clone(), handle);
        self.dyna_libs.insert(
            handle,
            LoadedDynaLib {
                key: canon_key,
                base_addr: lib_base,
                total_span,
                seg_ranges,
                exports,
                fini_abs,
                refcount: 1,
                deferred_close: false,
            },
        );
        self.dyna_load_order.push(handle);
        Ok((handle, 0))
    }

    pub(super) fn sys_dyna_sym(
        &mut self,
        handle: i64,
        sym_ptr: i64,
        sym_len: i64,
        expected_abi: i64,
    ) -> Result<(i64, i64), SysError> {
        let lib = self.dyna_libs.get(&handle).ok_or(SysError::Ebadf)?;
        if lib.deferred_close {
            return Err(SysError::Ebadf);
        }
        let lib_base = lib.base_addr;
        let sym_name = read_guest_utf8(self, sym_ptr, sym_len)?;
        let lib = self.dyna_libs.get(&handle).ok_or(SysError::Ebadf)?;
        let exp = lib.exports.get(&sym_name).ok_or(SysError::Enoent)?;
        if expected_abi != 0 && exp.abi_fingerprint != expected_abi {
            return Err(SysError::Einval);
        }
        let (seg_start, seg_len) = lib.seg_ranges[exp.seg_idx as usize];
        let _ = (seg_len, lib_base);
        let abs_addr = seg_start + exp.offset;
        if self
            .memory
            .check_range(i128::from(abs_addr), 1, AccessKind::Exec)
            .is_err()
            && self
                .memory
                .check_range(i128::from(abs_addr), 1, AccessKind::Read)
                .is_err()
        {
            return Err(SysError::Einval);
        }
        Ok((abs_addr, 0))
    }

    fn controller_inside_lib(&self, base: i64, span: i64) -> bool {
        let end = i128::from(base) + i128::from(span);
        self.controllers.iter().any(|c| {
            c.exec == ExecState::Running
                && i128::from(c.pc) >= i128::from(base)
                && i128::from(c.pc) < end
        })
    }

    pub(super) fn unload_dyna_handle(&mut self, handle: i64, hook_runner: Option<usize>) {
        let Some(lib) = self.dyna_libs.get(&handle).cloned() else {
            return;
        };
        if let (Some(fini_abs), Some(runner_idx)) = (lib.fini_abs, hook_runner) {
            let _ = self.run_dyna_hook_serial(runner_idx, fini_abs);
        }
        if self.dyna_by_key.get(&lib.key) == Some(&handle) {
            self.dyna_by_key.remove(&lib.key);
        }
        self.dyna_libs.remove(&handle);
        unmap_seg_ranges(self, &lib.seg_ranges);
    }

    pub(super) fn sys_dyna_close(
        &mut self,
        index: usize,
        handle: i64,
        mode: i64,
    ) -> Result<(i64, i64), SysError> {
        if !matches!(mode, 0 | 1) {
            return Err(SysError::Einval);
        }
        let lib = self.dyna_libs.get_mut(&handle).ok_or(SysError::Ebadf)?;
        if lib.deferred_close {
            return Err(SysError::Ebadf);
        }
        if lib.refcount > 1 {
            lib.refcount -= 1;
            return Ok((0, 0));
        }
        let base = lib.base_addr;
        let span = lib.total_span;
        let key = lib.key.clone();
        if self.controller_inside_lib(base, span) {
            if mode == 0 {
                return Err(SysError::Eacces);
            }
            if let Some(lib_mut) = self.dyna_libs.get_mut(&handle) {
                lib_mut.refcount = 0;
                lib_mut.deferred_close = true;
            }
            if self.dyna_by_key.get(&key) == Some(&handle) {
                self.dyna_by_key.remove(&key);
            }
            return Ok((0, 0));
        }
        self.unload_dyna_handle(handle, Some(index));
        Ok((0, 0))
    }

    pub(super) fn reap_deferred_dyna_libs(&mut self) {
        let deferred_handles: Vec<(i64, i64, i64)> = self
            .dyna_libs
            .iter()
            .filter_map(|(&h, lib)| {
                lib.deferred_close
                    .then_some((h, lib.base_addr, lib.total_span))
            })
            .collect();
        if deferred_handles.is_empty() {
            return;
        }
        for (handle, base, span) in deferred_handles {
            if !self.controller_inside_lib(base, span) {
                let runner = self
                    .controllers
                    .iter()
                    .position(|c| c.exec == ExecState::Running);
                self.unload_dyna_handle(handle, runner);
            }
        }
    }
}
