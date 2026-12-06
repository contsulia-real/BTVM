use crate::core::{self, H, Width};
use crate::host::{ClockId, OpenFlags, SeekWhence, SysError};
use crate::memory::{AccessKind, Permissions};

use super::{ExecState, Vm};

impl Vm {
    pub(super) fn execute_syscall(
        &mut self,
        index: usize,
        resp_addr: i64,
        req: [i64; 5],
        next_pc: i64,
    ) {
        if self.vector_backend.has_any_device_state() {
            self.vector_backend.invalidate_device_cache(&self.memory);
        }
        self.syscalls_executed += 1;
        let [nr, a0, a1, a2, a3] = req;
        if nr == 0 {
            // SYS_EXIT: terminate all non-terminated controllers immediately; preserve faulted ones.
            self.exit_code = Some(a0);
            for controller in &mut self.controllers {
                if controller.exec == ExecState::Running {
                    controller.exec = ExecState::Halted;
                    controller.joining = None;
                }
            }
            return;
        }
        let result = self.dispatch_syscall(index, resp_addr, nr, [a0, a1, a2, a3]);
        let (status, r0, r1) = match result {
            Ok((r0, r1)) if (-H..=H).contains(&r0) && (-H..=H).contains(&r1) => (0, r0, r1),
            Ok(_) => (SysError::Eoverflow.code(), 0, 0),
            Err(error) => (error.code(), 0, 0),
        };
        let memory = Self::exclusive(&mut self.memory);
        memory
            .write_int_unchecked(resp_addr, Width::W27, status)
            .expect("status fits W27");
        memory
            .write_int_unchecked(resp_addr + 27, Width::W27, r0)
            .expect("r0 fits W27");
        memory
            .write_int_unchecked(resp_addr + 54, Width::W27, r1)
            .expect("r1 fits W27");
        if memory.has_writable_exec() {
            memory.bump_code_epoch();
        }
        self.controllers[index].pc = next_pc;
    }

    fn ranges_overlap(a_start: i128, a_len: i128, b_start: i128, b_len: i128) -> bool {
        a_len > 0 && b_len > 0 && a_start < b_start + b_len && b_start < a_start + a_len
    }

    fn dispatch_syscall(
        &mut self,
        index: usize,
        resp_addr: i64,
        nr: i64,
        args: [i64; 4],
    ) -> Result<(i64, i64), SysError> {
        /// Upper bound on temporary host I/O buffer size per `SYS_READ`/`SYS_WRITE` call (64 KiB).
        const IO_CHUNK_BYTES: usize = 65_536;

        let [a0, a1, a2, a3] = args;
        let resp_start = i128::from(resp_addr);
        match nr {
            // 1 SYS_CLOCK(clock_id)
            1 => {
                let id = ClockId::from_word(a0)?;
                let ts = self.host.clock(id)?;
                Ok((ts.sec, ts.subsec_ns))
            }
            // 2 SYS_ARGC()
            2 => Ok((self.host.argc()?, 0)),
            // 3 SYS_ARGV(index, buf, cap)
            3 => {
                if a2 < 0 {
                    return Err(SysError::Einval);
                }
                let total = self.host.argv_len(a0)?;
                if !(0..=H).contains(&total) {
                    return Err(SysError::Eoverflow);
                }
                let target = total.min(a2);
                let mut written = 0_i64;
                if target > 0 {
                    let trit_len = i128::from(target) * 9;
                    self.memory
                        .check_range(i128::from(a1), trit_len, AccessKind::Write)
                        .map_err(|_| SysError::Efault)?;
                    if Self::ranges_overlap(i128::from(a1), trit_len, resp_start, 81) {
                        return Err(SysError::Einval);
                    }
                    let total_target = usize::try_from(target).map_err(|_| SysError::Enomem)?;
                    let buf_cap = total_target.min(IO_CHUNK_BYTES);
                    let mut bytes = vec![0u8; buf_cap];
                    let mut offset = 0_usize;
                    while offset < total_target {
                        let chunk = (total_target - offset).min(buf_cap);
                        let copied = self.host.copy_argv(a0, offset, &mut bytes[..chunk])?;
                        if copied > chunk {
                            return Err(SysError::Eio);
                        }
                        if copied == 0 {
                            break;
                        }
                        let memory = Self::exclusive(&mut self.memory);
                        for (i, &byte) in bytes[..copied].iter().enumerate() {
                            memory
                                .write_int_unchecked(
                                    a1 + ((offset + i) as i64) * 9,
                                    Width::W9,
                                    i64::from(byte),
                                )
                                .expect("u8 fits W9");
                        }
                        offset += copied;
                        if copied < chunk {
                            break;
                        }
                    }
                    written = offset as i64;
                }
                Ok((written, total))
            }
            // 9 SYS_READ(fd, buf, count, mode)
            9 => {
                let (fd, buf, count, mode) = (a0, a1, a2, a3);
                if count < 0 || !matches!(mode, 0 | 1) {
                    return Err(SysError::Einval);
                }
                if mode == 1 && count % 5 != 0 {
                    return Err(SysError::Einval);
                }
                let trit_len = if mode == 0 {
                    i128::from(count) * 9
                } else {
                    i128::from(count)
                };
                let byte_len = if mode == 0 { count } else { count / 5 };
                if count > 0 {
                    self.memory
                        .check_range(i128::from(buf), trit_len, AccessKind::Write)
                        .map_err(|_| SysError::Efault)?;
                    if Self::ranges_overlap(i128::from(buf), trit_len, resp_start, 81) {
                        return Err(SysError::Einval);
                    }
                }
                // Bounded scratch buffer prevents OOM on huge sparse guest requests;
                // SYS_READ partial-read semantics allow returning fewer items than requested.
                let cap = byte_len.min(IO_CHUNK_BYTES as i64) as usize;
                let mut raw = vec![0u8; cap];
                let read_bytes = self.host.read(fd, &mut raw)?;
                if read_bytes > raw.len() {
                    return Err(SysError::Eio);
                }
                if mode == 0 {
                    let memory = Self::exclusive(&mut self.memory);
                    for (i, &byte) in raw[..read_bytes].iter().enumerate() {
                        memory
                            .write_int_unchecked(buf + (i as i64) * 9, Width::W9, i64::from(byte))
                            .expect("u8 fits W9");
                    }
                    Ok((read_bytes as i64, 0))
                } else {
                    let mut trits = Vec::with_capacity(read_bytes * 5);
                    for &byte in &raw[..read_bytes] {
                        let block = core::unpack_5trits(byte).map_err(|_| SysError::Eio)?;
                        trits.extend_from_slice(&block);
                    }
                    if !trits.is_empty() {
                        Self::exclusive(&mut self.memory).write_trits_unchecked(buf, &trits);
                    }
                    Ok(((read_bytes * 5) as i64, 0))
                }
            }
            // 10 SYS_WRITE(fd, buf, count, mode)
            10 => {
                let (fd, buf, count, mode) = (a0, a1, a2, a3);
                if count < 0 || !matches!(mode, 0 | 1) {
                    return Err(SysError::Einval);
                }
                if mode == 1 && count % 5 != 0 {
                    return Err(SysError::Einval);
                }
                let trit_len = if mode == 0 {
                    i128::from(count) * 9
                } else {
                    i128::from(count)
                };
                let byte_len = if mode == 0 { count } else { count / 5 };
                if count > 0 {
                    self.memory
                        .check_range(i128::from(buf), trit_len, AccessKind::Read)
                        .map_err(|_| SysError::Efault)?;
                }
                if mode == 0 && count > 0 {
                    // Validate every tryte in [0..count) before writing a single host byte,
                    // skipping unallocated sparse Banks with zero heap allocation.
                    self.memory.validate_byte_trytes_exclusive(buf, count)?;
                }
                let chunk_bytes = byte_len.min(IO_CHUNK_BYTES as i64) as usize;
                let raw = if chunk_bytes == 0 {
                    Vec::new()
                } else if mode == 0 {
                    let mut bytes = Vec::with_capacity(chunk_bytes);
                    let memory = Self::exclusive(&mut self.memory);
                    for i in 0..chunk_bytes {
                        let val =
                            memory.read_int_exclusive_unchecked(buf + (i as i64) * 9, Width::W9);
                        bytes.push(val as u8);
                    }
                    bytes
                } else {
                    let mut trits = vec![0; chunk_bytes * 5];
                    Self::exclusive(&mut self.memory)
                        .read_trits_into_exclusive_unchecked(buf, &mut trits);
                    trits
                        .as_chunks::<5>()
                        .0
                        .iter()
                        .copied()
                        .map(core::pack_5trits)
                        .collect()
                };
                let written_bytes = self.host.write(fd, &raw)?;
                if written_bytes > raw.len() {
                    return Err(SysError::Eio);
                }
                if mode == 0 {
                    Ok((written_bytes as i64, 0))
                } else {
                    Ok(((written_bytes * 5) as i64, 0))
                }
            }
            // 11 SYS_OPEN(path_buf, path_len, flags, dir_id)
            11 => {
                /// Upper bound on sandbox relative path length in bytes (64 KiB) to prevent huge allocations.
                const MAX_OPEN_PATH_BYTES: i64 = 65_536;

                let (path_buf, path_len, flag_word, dir_id) = (a0, a1, a2, a3);
                if path_len < 1 {
                    return Err(SysError::Einval);
                }
                let flags = OpenFlags::from_word(flag_word)?;
                let trit_len = i128::from(path_len) * 9;
                self.memory
                    .check_range(i128::from(path_buf), trit_len, AccessKind::Read)
                    .map_err(|_| SysError::Efault)?;
                if path_len > MAX_OPEN_PATH_BYTES {
                    return Err(SysError::Einval);
                }
                let n = usize::try_from(path_len).map_err(|_| SysError::Enomem)?;
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(n).map_err(|_| SysError::Enomem)?;
                let memory = Self::exclusive(&mut self.memory);
                for i in 0..n {
                    let val =
                        memory.read_int_exclusive_unchecked(path_buf + (i as i64) * 9, Width::W9);
                    if !(0..=255).contains(&val) {
                        return Err(SysError::Einval);
                    }
                    bytes.push(val as u8);
                }
                let path = String::from_utf8(bytes).map_err(|_| SysError::Einval)?;
                let fd = self.host.open(dir_id, &path, flags)?;
                Ok((fd, 0))
            }
            // 12 SYS_CLOSE(fd)
            12 => {
                self.host.close(a0)?;
                Ok((0, 0))
            }
            // 13 SYS_SEEK(fd, offset_bytes, whence)
            13 => {
                let whence = SeekWhence::from_word(a2)?;
                let pos = self.host.seek(a0, a1, whence)?;
                Ok((pos, 0))
            }
            // 14 SYS_STAT(fd)
            14 => {
                let stat = self.host.stat(a0)?;
                Ok((stat.size, stat.kind as i64))
            }
            // 18 SYS_MEM_MAP(hint, len, perms, flags)
            18 => {
                let perms = Permissions::from_syscall_word(a2).ok_or(SysError::Einval)?;
                let fixed = match a3 {
                    0 => false,
                    1 => true,
                    _ => return Err(SysError::Einval),
                };
                let addr = Self::exclusive(&mut self.memory).map_region(a0, a1, perms, fixed)?;
                Ok((addr, 0))
            }
            // 19 SYS_MEM_UNMAP(addr, len)
            19 => {
                if a1 >= 1 && Self::ranges_overlap(i128::from(a0), i128::from(a1), resp_start, 81) {
                    return Err(SysError::Einval);
                }
                Self::exclusive(&mut self.memory).unmap_region(a0, a1)?;
                Ok((0, 0))
            }
            // 20 SYS_MEM_PROTECT(addr, len, perms)
            20 => {
                let perms = Permissions::from_syscall_word(a2).ok_or(SysError::Einval)?;
                if !perms.write
                    && a1 >= 1
                    && Self::ranges_overlap(i128::from(a0), i128::from(a1), resp_start, 81)
                {
                    return Err(SysError::Einval);
                }
                Self::exclusive(&mut self.memory).protect_region(a0, a1, perms)?;
                Ok((0, 0))
            }
            // 27 SYS_DYNA_OPEN(dir_id, path_ptr, path_len, flags)
            27 => self.sys_dyna_open(index, a0, a1, a2, a3),
            // 28 SYS_DYNA_SYM(lib_handle, sym_ptr, sym_len, expected_abi_fp)
            28 => self.sys_dyna_sym(a0, a1, a2, a3),
            // 29 SYS_DYNA_CLOSE(lib_handle, mode)
            29 => self.sys_dyna_close(index, a0, a1),
            _ => Err(SysError::Enosys),
        }
    }
}
