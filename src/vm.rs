//! BTVM controller state and instruction scheduling.

use crate::worker_pool::{Task, WorkerPool};
use std::sync::Arc;

use crate::core::{self, Trit, Width, H};
use crate::host::{ClockId, Host, MemoryHost, OpenFlags, SeekWhence, SysError};
use crate::isa::{Opcode, OPCODE_SPECS};
use crate::memory::{AccessKind, Memory, MemoryError, Permissions};
use crate::tcim::{self, Control, MemoryAccess};
use crate::tef::{TefError, TefProgram};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i8)]
pub enum ExecState {
    Faulted = -1,
    Halted = 0,
    Running = 1,
}

impl ExecState {
    pub const fn to_trit(self) -> Trit {
        self as Trit
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultKind {
    IllegalInstruction,
    IllegalOperand,
    DivisionByZero,
    InvalidFloatConversion,
    AddressOverflow,
    UnmappedMemory,
    AccessViolation,
    SoftwareTrap,
    ControllerDeadlock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultDetail {
    Address(i128),
    ElementIndex(i64),
    TrapCode(i64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault {
    pub kind: FaultKind,
    pub pc: i64,
    pub detail: Option<FaultDetail>,
}

impl Fault {
    pub(crate) fn from_memory(pc: i64, error: MemoryError) -> Self {
        let (kind, address) = match error {
            MemoryError::AddressOverflow(address) => (FaultKind::AddressOverflow, address),
            MemoryError::UnmappedMemory(address) => (FaultKind::UnmappedMemory, address.into()),
            MemoryError::AccessViolation(address) => (FaultKind::AccessViolation, address.into()),
            _ => unreachable!("unexpected memory error during execution: {error}"),
        };
        Self {
            kind,
            pc,
            detail: Some(FaultDetail::Address(address)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScheduleMode {
    #[default]
    RoundRobin,
    BankParallel,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingJoin {
    pub target_cid: i64,
    pub dest_addr: i64,
    pub next_pc: i64,
}

#[derive(Debug)]
pub struct Controller {
    id: i64,
    fp: i64,
    pc: i64,
    exec: ExecState,
    fault: Option<Fault>,
    joining: Option<PendingJoin>,
}

impl Controller {
    fn new(id: i64, pc: i64, fp: i64) -> Self {
        Self {
            id,
            fp,
            pc,
            exec: ExecState::Running,
            fault: None,
            joining: None,
        }
    }

    pub fn id(&self) -> i64 {
        self.id
    }

    pub fn fp(&self) -> i64 {
        self.fp
    }

    pub fn pc(&self) -> i64 {
        self.pc
    }

    pub fn exec_state(&self) -> ExecState {
        self.exec
    }

    pub fn fault(&self) -> Option<&Fault> {
        self.fault.as_ref()
    }

    pub fn is_waiting(&self) -> bool {
        self.joining.is_some()
    }

    fn is_ready(&self) -> bool {
        self.exec == ExecState::Running && !self.is_waiting()
    }

    fn fail(&mut self, fault: Fault) {
        self.exec = ExecState::Faulted;
        self.fault = Some(fault);
        self.joining = None;
    }
}

#[derive(Clone, Debug)]
pub struct ExecutionProfile {
    pub total_instructions: u64,
    pub opcode_counts: [u64; 61],
    pub pc_counts: std::collections::HashMap<i64, u64>,
}

impl Default for ExecutionProfile {
    fn default() -> Self {
        Self {
            total_instructions: 0,
            opcode_counts: [0; 61],
            pc_counts: std::collections::HashMap::new(),
        }
    }
}

impl ExecutionProfile {
    pub fn record(&mut self, pc: i64, opcode: Opcode) {
        self.total_instructions += 1;
        self.opcode_counts[opcode as usize] += 1;
        *self.pc_counts.entry(pc).or_insert(0) += 1;
    }

    pub fn top_opcodes(&self, limit: usize) -> Vec<(Opcode, u64)> {
        let mut items: Vec<(Opcode, u64)> = OPCODE_SPECS
            .iter()
            .enumerate()
            .filter_map(|(idx, spec)| {
                let count = self.opcode_counts[idx];
                (count > 0).then_some((spec.opcode, count))
            })
            .collect();
        items.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| (a.0 as usize).cmp(&(b.0 as usize)))
        });
        items.truncate(limit);
        items
    }

    pub fn top_pcs(&self, limit: usize) -> Vec<(i64, u64)> {
        let mut items: Vec<(i64, u64)> =
            self.pc_counts.iter().map(|(&pc, &cnt)| (pc, cnt)).collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        items.truncate(limit);
        items
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraceEvent {
    pub step: u64,
    pub controller_id: i64,
    pub pc: i64,
    pub opcode: Opcode,
}

#[derive(Clone, Debug, Default)]
struct TraceBuffer {
    limit: usize,
    total: u64,
    events: Vec<TraceEvent>,
}

pub struct Vm {
    memory: Arc<Memory>,
    host: Box<dyn Host>,
    pool: WorkerPool,
    decode_cache: tcim::DecodeCache,
    single_runs: u64,
    controllers: Vec<Controller>,
    mode: ScheduleMode,
    cursor: usize,
    parallel_batches: u64,
    largest_batch: usize,
    exit_code: Option<i64>,
    syscalls_executed: u64,
    profile: Option<ExecutionProfile>,
    trace: Option<TraceBuffer>,
    max_steps: Option<u64>,
    executed_steps: u64,
    step_limit_reached: bool,
}

impl Vm {
    pub fn load(program: &TefProgram) -> Result<Self, TefError> {
        program.load_vm()
    }

    pub fn load_with_host(program: &TefProgram, host: Box<dyn Host>) -> Result<Self, TefError> {
        let mut vm = program.load_vm()?;
        vm.host = host;
        Ok(vm)
    }

    pub fn new(memory: Memory, entry: i64) -> Self {
        Self::with_schedule_mode(memory, entry, ScheduleMode::default())
    }

    pub fn with_schedule_mode(memory: Memory, entry: i64, mode: ScheduleMode) -> Self {
        Self::with_host(memory, entry, mode, Box::new(MemoryHost::new()))
    }

    pub fn with_host(memory: Memory, entry: i64, mode: ScheduleMode, host: Box<dyn Host>) -> Self {
        Self {
            memory: Arc::new(memory),
            host,
            pool: WorkerPool::default(),
            decode_cache: tcim::DecodeCache::new(),
            single_runs: 0,
            controllers: vec![Controller::new(0, entry, 0)],
            mode,
            cursor: 0,
            parallel_batches: 0,
            largest_batch: 0,
            exit_code: None,
            syscalls_executed: 0,
            profile: None,
            trace: None,
            max_steps: None,
            executed_steps: 0,
            step_limit_reached: false,
        }
    }

    pub fn enable_profiling(&mut self, enabled: bool) {
        if enabled {
            self.profile.get_or_insert_with(ExecutionProfile::default);
        } else {
            self.profile = None;
        }
    }

    pub fn profile(&self) -> Option<&ExecutionProfile> {
        self.profile.as_ref()
    }

    pub fn enable_tracing(&mut self, limit: usize) {
        self.trace = Some(TraceBuffer {
            limit,
            total: 0,
            events: Vec::new(),
        });
    }

    pub fn disable_tracing(&mut self) {
        self.trace = None;
    }

    pub fn trace_events(&self) -> &[TraceEvent] {
        self.trace
            .as_ref()
            .map_or(&[], |trace| trace.events.as_slice())
    }

    pub fn trace_total(&self) -> u64 {
        self.trace.as_ref().map_or(0, |trace| trace.total)
    }

    pub fn set_max_steps(&mut self, limit: Option<u64>) {
        self.max_steps = limit;
        self.step_limit_reached = false;
    }

    pub fn executed_steps(&self) -> u64 {
        self.executed_steps
    }

    pub fn step_limit_reached(&self) -> bool {
        self.step_limit_reached
    }

    #[inline]
    fn record_execution(&mut self, controller_id: i64, pc: i64, opcode: Opcode) {
        self.executed_steps += 1;
        if let Some(ref mut profile) = self.profile {
            profile.record(pc, opcode);
        }
        if let Some(ref mut trace) = self.trace {
            trace.total += 1;
            if trace.events.len() < trace.limit {
                trace.events.push(TraceEvent {
                    step: self.executed_steps,
                    controller_id,
                    pc,
                    opcode,
                });
            }
        }
    }

    pub fn set_host(&mut self, host: Box<dyn Host>) {
        self.host = host;
    }

    pub fn host(&self) -> &dyn Host {
        &*self.host
    }

    pub fn host_mut(&mut self) -> &mut dyn Host {
        &mut *self.host
    }

    pub fn exit_code(&self) -> Option<i64> {
        self.exit_code
    }

    pub fn syscalls_executed(&self) -> u64 {
        self.syscalls_executed
    }

    pub fn schedule_mode(&self) -> ScheduleMode {
        self.mode
    }

    pub fn set_schedule_mode(&mut self, mode: ScheduleMode) {
        self.mode = mode;
    }

    pub fn controllers(&self) -> &[Controller] {
        &self.controllers
    }

    pub fn controller(&self, id: i64) -> Option<&Controller> {
        usize::try_from(id)
            .ok()
            .and_then(|index| self.controllers.get(index))
    }

    pub fn any_faulted(&self) -> bool {
        self.controllers
            .iter()
            .any(|controller| controller.exec == ExecState::Faulted)
    }

    pub fn single_instruction_parallel_runs(&self) -> u64 {
        self.single_runs
    }

    pub fn parallel_batches_executed(&self) -> u64 {
        self.parallel_batches
    }

    pub fn max_parallel_batch_size(&self) -> usize {
        self.largest_batch
    }

    pub fn fp(&self) -> i64 {
        self.controllers[0].fp()
    }

    pub fn pc(&self) -> i64 {
        self.controllers[0].pc()
    }

    pub fn exec_state(&self) -> ExecState {
        self.controllers[0].exec_state()
    }

    pub fn fault(&self) -> Option<&Fault> {
        self.controllers[0].fault()
    }

    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    pub fn memory_mut(&mut self) -> &mut Memory {
        let memory = Self::exclusive(&mut self.memory);
        memory.bump_code_epoch();
        memory
    }

    fn exclusive(memory: &mut Arc<Memory>) -> &mut Memory {
        Arc::get_mut(memory).expect("no active workers outside execution")
    }

    /// Reads a nonempty mapped interval for the host, independent of guest permissions.
    pub fn inspect_memory(&self, start: i128, len: usize) -> Result<Vec<Trit>, MemoryError> {
        let limit = i128::from(H);
        if !(-limit..=limit).contains(&start) {
            return Err(MemoryError::AddressOverflow(start));
        }
        if len == 0 {
            return Err(MemoryError::InvalidLength(0));
        }
        if len as i128 > limit - start + 1 {
            return Err(MemoryError::AddressOverflow(limit + 1));
        }

        let start = start as i64;
        let end = start + len as i64;
        let regions = self.memory.regions();
        let index = regions.partition_point(|region| region.start + region.len <= start);
        let mut cursor = start;
        for region in &regions[index..] {
            if region.start > cursor {
                break;
            }
            cursor = region.start + region.len;
            if cursor >= end {
                return Ok(self.memory.read_trits_unchecked(start, len));
            }
        }
        Err(MemoryError::UnmappedMemory(cursor))
    }

    fn apply_control(&mut self, index: usize, control: Result<Control, Fault>) -> bool {
        let controller = &mut self.controllers[index];
        match control {
            Ok(Control::Continue(next_pc)) => controller.pc = next_pc,
            Ok(Control::SetFp { fp, next_pc }) => {
                controller.fp = fp;
                controller.pc = next_pc;
            }
            Ok(Control::Spawn {
                target,
                fp,
                next_pc,
            }) => {
                controller.pc = next_pc;
                let id = self.controllers.len() as i64;
                self.controllers.push(Controller::new(id, target, fp));
            }
            Ok(Control::BlockJoin(join)) => controller.joining = Some(join),
            Ok(Control::Syscall { .. }) => {
                unreachable!("SYSCALL executes through execute_serial")
            }
            Ok(Control::Halt) => controller.exec = ExecState::Halted,
            Err(fault) => controller.fail(fault),
        }
        self.controllers[index].exec != ExecState::Running
    }

    fn execute_syscall(&mut self, index: usize, resp_addr: i64, req: [i64; 5], next_pc: i64) {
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
        let result = self.dispatch_syscall(resp_addr, nr, [a0, a1, a2, a3]);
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
            _ => Err(SysError::Enosys),
        }
    }

    fn wake_joiners(&mut self) {
        loop {
            let mut newly_faulted = false;
            for index in 0..self.controllers.len() {
                let Some(join) = self.controllers[index].joining else {
                    continue;
                };
                let state = self.controllers[join.target_cid as usize].exec;
                if state != ExecState::Running {
                    if let Err(error) =
                        self.memory
                            .check_range(join.dest_addr.into(), 1, AccessKind::Write)
                    {
                        let controller = &mut self.controllers[index];
                        controller.fail(Fault::from_memory(controller.pc, error));
                        newly_faulted = true;
                        continue;
                    }
                    let memory = Self::exclusive(&mut self.memory);
                    memory.write_trit_unchecked(join.dest_addr, state.to_trit());
                    if memory.has_writable_exec() {
                        memory.bump_code_epoch();
                    }
                    self.controllers[index].pc = join.next_pc;
                    self.controllers[index].joining = None;
                }
            }
            if !newly_faulted {
                break;
            }
        }
    }

    fn resolve_deadlock(&mut self) -> bool {
        if self
            .controllers
            .iter()
            .all(|controller| !controller.is_waiting())
        {
            return false;
        }

        // With no ready controllers, every live controller has one edge to a live target.
        // Repeatedly remove the vertices with no incoming edge. Only cycle members remain.
        let mut incoming = vec![0; self.controllers.len()];
        for join in self
            .controllers
            .iter()
            .filter_map(|controller| controller.joining)
        {
            incoming[join.target_cid as usize] += 1;
        }
        let mut leaves: Vec<_> = self
            .controllers
            .iter()
            .enumerate()
            .filter(|(index, controller)| controller.is_waiting() && incoming[*index] == 0)
            .map(|(index, _)| index)
            .collect();
        while let Some(index) = leaves.pop() {
            let target = self.controllers[index].joining.unwrap().target_cid as usize;
            incoming[target] -= 1;
            if incoming[target] == 0 {
                leaves.push(target);
            }
        }
        for (controller, degree) in self.controllers.iter_mut().zip(incoming) {
            if degree != 0 {
                controller.fail(Fault {
                    kind: FaultKind::ControllerDeadlock,
                    pc: controller.pc,
                    detail: None,
                });
            }
        }
        self.wake_joiners();
        true
    }

    fn ready_from(&self, start: usize) -> Option<usize> {
        let len = self.controllers.len();
        (start..len)
            .chain(0..start)
            .find(|&i| self.controllers[i].is_ready())
    }

    fn execute_serial(&mut self, index: usize, plan: Result<tcim::Plan, Fault>) {
        let writes_exec = plan.as_ref().is_ok_and(|p| p.writes_exec_region);
        let cid = self.controllers[index].id();
        let control = plan.map(|plan| {
            self.record_execution(cid, plan.pc, plan.opcode);
            plan.commit(MemoryAccess::Exclusive(Self::exclusive(&mut self.memory)));
            plan.control
        });
        if writes_exec {
            Self::exclusive(&mut self.memory).bump_code_epoch();
        }
        if let Ok(Control::Syscall {
            resp_addr,
            req,
            next_pc,
        }) = control
        {
            self.execute_syscall(index, resp_addr, req, next_pc);
        } else if self.apply_control(index, control) {
            self.wake_joiners();
        }
        self.cursor = (index + 1) % self.controllers.len();
    }

    fn execute_parallel_round(&mut self, first: usize) {
        let len = self.controllers.len();
        let mut batch: Vec<(usize, tcim::Plan)> = Vec::new();
        for index in (first..len).chain(0..first) {
            if self
                .max_steps
                .is_some_and(|limit| self.executed_steps + (batch.len() as u64) >= limit)
            {
                break;
            }
            if !self.controllers[index].is_ready() {
                continue;
            }
            match tcim::plan(
                Self::exclusive(&mut self.memory),
                &mut self.decode_cache,
                &self.controllers,
                index,
                true,
            ) {
                Ok(plan)
                    if self.can_batch(index, &plan)
                        && batch.iter().all(|(_, other)| !plan.conflicts_with(other)) =>
                {
                    batch.push((index, plan));
                }
                plan if batch.is_empty() => {
                    self.execute_serial(index, plan);
                    return;
                }
                // Replan this instruction after committing the preceding ones, since their
                // writes may affect its operands, its instruction bytes or its fault.
                _ => break,
            }
        }

        if batch.len() == 1 {
            let (index, plan) = batch.pop().unwrap();
            if plan.commit_sharded(&mut self.memory, &mut self.pool) {
                let cid = self.controllers[index].id();
                self.record_execution(cid, plan.pc, plan.opcode);
                self.single_runs += 1;
                if plan.writes_exec_region {
                    Self::exclusive(&mut self.memory).bump_code_epoch();
                }
                self.apply_control(index, Ok(plan.control));
                self.cursor = (index + 1) % len;
            } else {
                self.execute_serial(index, Ok(plan));
            }
            return;
        }
        for (index, plan) in &batch {
            let cid = self.controllers[*index].id();
            self.record_execution(cid, plan.pc, plan.opcode);
        }
        let batch = Arc::new(batch);
        let tasks = (0..batch.len())
            .map(|i| {
                let batch = Arc::clone(&batch);
                let memory = Arc::clone(&self.memory);
                Box::new(move || batch[i].1.commit(MemoryAccess::Shared(&memory))) as Task
            })
            .collect();
        self.pool.execute(tasks);
        self.parallel_batches += 1;
        self.largest_batch = self.largest_batch.max(batch.len());
        let mut stopped = false;
        for &(index, ref plan) in batch.iter() {
            stopped |= self.apply_control(index, Ok(plan.control));
            self.cursor = (index + 1) % len;
        }
        if stopped {
            self.wake_joiners();
        }
    }

    fn can_batch(&self, index: usize, plan: &tcim::Plan) -> bool {
        // A HALT with waiters also commits their JOIN writes.
        let wakes_joiners = matches!(plan.control, Control::Halt)
            && self.controllers.iter().any(|controller| {
                controller
                    .joining
                    .is_some_and(|join| join.target_cid == index as i64)
            });
        !plan.requires_serial() && !wakes_joiners
    }

    fn schedule(&mut self, mode: ScheduleMode) -> bool {
        let Some(index) = self.ready_from(self.cursor) else {
            return self.resolve_deadlock();
        };
        match mode {
            ScheduleMode::RoundRobin => {
                let plan = tcim::plan(
                    Self::exclusive(&mut self.memory),
                    &mut self.decode_cache,
                    &self.controllers,
                    index,
                    false,
                );
                self.execute_serial(index, plan);
            }
            ScheduleMode::BankParallel => self.execute_parallel_round(index),
        }
        true
    }

    /// Executes one ready controller's instruction in round-robin order.
    pub fn step(&mut self) -> ExecState {
        self.schedule(ScheduleMode::RoundRobin);
        self.exec_state()
    }

    pub fn run(&mut self) -> ExecState {
        if let Some(limit) = self.max_steps {
            while self.executed_steps < limit && self.schedule(self.mode) {}
            if self.executed_steps >= limit && self.exec_state() == ExecState::Running {
                self.step_limit_reached = true;
            }
        } else {
            while self.schedule(self.mode) {}
        }
        self.exec_state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{encode_balanced_i64, Width, BANK_SIZE};
    use crate::isa::{
        encode_instruction, AddrDesc, Instruction, Opcode, Operand, QtyDesc, TargetDesc,
    };
    use crate::memory::{MemoryRegion, Permissions};
    use AddrDesc::*;
    use Opcode::*;
    use Operand::{Addr, Immediate, Quantity, Target};

    const PC: i64 = 2000;
    const X: Permissions = Permissions {
        read: false,
        write: false,
        exec: true,
    };
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        exec: false,
    };
    const RWX: Permissions = Permissions { exec: true, ..RW };
    const W: Permissions = Permissions {
        read: false,
        write: true,
        exec: false,
    };
    const R: Permissions = Permissions {
        read: true,
        write: false,
        exec: false,
    };

    fn load(memory: &mut Memory, start: i64, len: i64, perms: Permissions, data: &[Trit]) {
        memory
            .load_region(MemoryRegion { start, len, perms }, data)
            .unwrap();
    }

    fn code(opcode: Opcode, width: Width, operands: Vec<Operand>) -> Vec<Trit> {
        encode_instruction(&Instruction {
            opcode,
            mode: crate::isa::InstructionMode::Int(width),
            operands,
        })
    }

    fn system(opcode: Opcode) -> Vec<Trit> {
        code(opcode, Width::W27, vec![])
    }

    fn execute(mut memory: Memory, code: &[Trit], pc: i64) -> Vm {
        load(&mut memory, pc, code.len() as i64, X, code);
        let mut vm = Vm::new(memory, pc);
        vm.step();
        vm
    }

    fn at_upper_bound(memory: Memory, code: &[Trit]) -> Vm {
        execute(memory, code, H + 1 - code.len() as i64)
    }

    fn target(desc: AddrDesc) -> Operand {
        Target(TargetDesc::Addr(desc))
    }

    fn assert_fault(vm: &mut Vm, pc: i64, kind: FaultKind, detail: Option<FaultDetail>) {
        let expected = Fault { kind, pc, detail };
        assert_eq!(vm.exec_state(), ExecState::Faulted);
        assert_eq!(vm.pc(), pc);
        assert_eq!(vm.fault(), Some(&expected));
        assert_eq!(vm.step(), ExecState::Faulted);
        assert_eq!(vm.run(), ExecState::Faulted);
        assert_eq!(vm.pc(), pc);
        assert_eq!(vm.fault(), Some(&expected));
    }

    fn address_fault(vm: &mut Vm, pc: i64, kind: FaultKind, address: i128) {
        assert_fault(vm, pc, kind, Some(FaultDetail::Address(address)));
    }

    #[test]
    fn controller_steps_runs_and_stays_stopped() {
        assert_eq!(
            [
                ExecState::Faulted.to_trit(),
                ExecState::Halted.to_trit(),
                ExecState::Running.to_trit()
            ],
            [-1, 0, 1]
        );
        let first = system(NOP);
        let next_pc = -2 + first.len() as i64;
        let program = [first, system(NOP), system(HALT)].concat();
        let halt_pc = -2 + (program.len() - system(HALT).len()) as i64;
        let mut memory = Memory::new();
        load(&mut memory, -2, 2, X, &program[..2]);
        load(&mut memory, 0, program.len() as i64 - 2, X, &program[2..]);
        let mut vm = Vm::new(memory, -2);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.fault(), None);
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(vm.pc(), next_pc);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.pc(), halt_pc);
        assert_eq!(vm.fault(), None);
        assert_eq!(vm.step(), ExecState::Halted);
        assert_eq!(vm.pc(), halt_pc);
    }

    #[test]
    fn fetch_distinguishes_invalid_fields_from_mapping_permission_and_bounds() {
        let reserved_opcode = encode_balanced_i64(2 - 40, 4).unwrap();
        let mut vm = execute(Memory::new(), &reserved_opcode, PC);
        assert_fault(&mut vm, PC, FaultKind::IllegalInstruction, None);

        let mut nop = system(NOP);
        nop[4] = 1; // NOP cannot use width mode 1.
        let mut vm = execute(Memory::new(), &nop, PC);
        assert_fault(&mut vm, PC, FaultKind::IllegalInstruction, None);

        let mut jmp = code(JMP, Width::W27, vec![target(Absolute9(0))]);
        jmp.truncate(6);
        jmp.extend([1, 1, 0, 0]); // next is forbidden for JMP.
        let mut vm = execute(Memory::new(), &jmp, PC);
        assert_fault(&mut vm, PC, FaultKind::IllegalInstruction, None);

        let nop = system(NOP);
        let mut vm = execute(Memory::new(), &nop[..5], PC);
        address_fault(&mut vm, PC, FaultKind::UnmappedMemory, i128::from(PC + 5));

        let mut memory = Memory::new();
        load(&mut memory, PC, 5, X, &nop[..5]);
        load(&mut memory, PC + 5, 1, R, &nop[5..]);
        let mut vm = Vm::new(memory, PC);
        vm.step();
        address_fault(&mut vm, PC, FaultKind::AccessViolation, i128::from(PC + 5));

        let pc = H - 4;
        let mut vm = execute(Memory::new(), &nop[..4], pc);
        address_fault(&mut vm, pc, FaultKind::AddressOverflow, i128::from(H) + 1);

        let pc = i64::MIN;
        let mut vm = Vm::new(Memory::new(), pc);
        vm.step();
        address_fault(&mut vm, pc, FaultKind::AddressOverflow, i128::from(pc));
    }

    #[test]
    fn all_address_and_quantity_forms_resolve_from_instruction_start() {
        let d = -2;
        let ptr = 80;
        let count = 120;
        let count_ptr = 160;
        for desc in [
            Absolute27(d),
            Absolute9(d as i16),
            PcRelative27(d - PC),
            PcRelative9((d - PC) as i16),
            IndirectAbsolute27(ptr),
            IndirectAbsolute9(ptr as i16),
            IndirectPcRelative27(ptr - PC),
            IndirectPcRelative9((ptr - PC) as i16),
        ] {
            for qty in [
                QtyDesc::Imm9(2),
                QtyDesc::Imm27(2),
                QtyDesc::Indirect(Absolute27(count)),
                QtyDesc::Indirect(IndirectPcRelative9((count_ptr - PC) as i16)),
            ] {
                let mut memory = Memory::new();
                load(&mut memory, -4, 12, RW, &[]);
                load(
                    &mut memory,
                    ptr,
                    27,
                    R,
                    &encode_balanced_i64(d, 27).unwrap(),
                );
                load(
                    &mut memory,
                    count,
                    27,
                    R,
                    &encode_balanced_i64(2, 27).unwrap(),
                );
                load(
                    &mut memory,
                    count_ptr,
                    27,
                    R,
                    &encode_balanced_i64(count, 27).unwrap(),
                );
                let fill = code(
                    FILL,
                    Width::W3,
                    vec![Addr(desc), Immediate(-5), Quantity(qty)],
                );
                let vm = execute(memory, &fill, PC);
                assert_eq!(vm.exec_state(), ExecState::Running, "{desc:?} {qty:?}");
                assert_eq!(vm.memory().read_int(d.into(), Width::W3), Ok(-5));
                assert_eq!(vm.memory().read_int((d + 3).into(), Width::W3), Ok(-5));
                assert_eq!(vm.memory().read_trit((d + 6).into()), Ok(0));
            }
        }
    }

    #[test]
    fn indirect_addresses_and_quantities_are_fixed_before_overlapping_writes() {
        let mut memory = Memory::new();
        load(&mut memory, -4, 96, RW, &[]);
        memory.write_int(0, Width::W27, -1).unwrap();
        memory.write_int(27, Width::W27, 2).unwrap();
        let fill = code(
            FILL,
            Width::W27,
            vec![
                Addr(IndirectAbsolute9(0)),
                Immediate(19),
                Quantity(QtyDesc::Indirect(Absolute9(27))),
            ],
        );
        let vm = execute(memory, &fill, PC);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.memory().read_int(-1, Width::W27), Ok(19));
        assert_eq!(vm.memory().read_int(26, Width::W27), Ok(19));
        assert_ne!(vm.memory().read_int(0, Width::W27), Ok(-1));
        assert_ne!(vm.memory().read_int(27, Width::W27), Ok(2));

        let mut memory = Memory::new();
        load(&mut memory, -2, 32, RW, &[]);
        memory.write_int(-2, Width::W27, 2).unwrap();
        let shl = code(
            SHL,
            Width::W3,
            vec![
                Addr(Absolute9(-2)),
                Addr(Absolute9(-2)),
                Quantity(QtyDesc::Indirect(Absolute9(-2))),
                Quantity(QtyDesc::Indirect(Absolute9(-2))),
            ],
        );
        let vm = execute(memory, &shl, PC);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.memory().read_int(-2, Width::W3), Ok(-9));
        assert_eq!(vm.memory().read_int(1, Width::W3), Ok(0));
    }

    #[test]
    fn ordinary_faults_follow_descriptor_quantity_access_overlap_arithmetic_and_pc_order() {
        let count = Quantity(QtyDesc::Imm9(1));
        let d = Addr(Absolute9(0));
        let a = Addr(Absolute9(30));
        let b = Addr(Absolute9(60));
        let mut vm = execute(
            Memory::new(),
            &code(
                ADD,
                Width::W27,
                vec![
                    Addr(IndirectAbsolute9(90)),
                    Addr(IndirectAbsolute9(120)),
                    b,
                    count,
                ],
            ),
            PC,
        );
        address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 90);

        let negative = Quantity(QtyDesc::Imm9(-1));
        let mut vm = execute(
            Memory::new(),
            &code(
                SHL,
                Width::W27,
                vec![d, a, negative, Quantity(QtyDesc::Indirect(Absolute9(90)))],
            ),
            PC,
        );
        address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 90);

        for (opcode, operands) in [
            (FILL, vec![d, Immediate(1), Quantity(QtyDesc::Imm9(0))]),
            (SHR, vec![d, a, negative, count]),
            (ROL, vec![d, a, count, negative]),
            (ROR, vec![d, a, negative, negative]),
        ] {
            let mut vm = execute(Memory::new(), &code(opcode, Width::W27, operands), PC);
            assert_fault(&mut vm, PC, FaultKind::IllegalOperand, None);
        }

        let mut memory = Memory::new();
        load(&mut memory, 0, 27, R, &[]);
        let mut vm = execute(memory, &code(ADD, Width::W27, vec![d, a, b, count]), PC);
        address_fault(&mut vm, PC, FaultKind::AccessViolation, 0);

        let mut memory = Memory::new();
        load(&mut memory, 0, 56, RW, &[]);
        load(&mut memory, 60, 27, W, &[]);
        let overlapping = Addr(Absolute9(1));
        let mut vm = execute(
            memory,
            &code(DIV, Width::W27, vec![d, overlapping, b, count]),
            PC,
        );
        address_fault(&mut vm, PC, FaultKind::AccessViolation, 60);

        let mut memory = Memory::new();
        load(&mut memory, 0, 100, RW, &[]);
        let mut vm = execute(
            memory,
            &code(DIV, Width::W27, vec![d, overlapping, b, count]),
            PC,
        );
        assert_fault(&mut vm, PC, FaultKind::IllegalOperand, None);

        let mut memory = Memory::new();
        load(&mut memory, 0, 100, RW, &[]);
        let div = code(DIV, Width::W27, vec![d, a, b, count]);
        let mut vm = at_upper_bound(memory, &div);
        assert_fault(
            &mut vm,
            H + 1 - div.len() as i64,
            FaultKind::DivisionByZero,
            Some(FaultDetail::ElementIndex(0)),
        );

        let mut memory = Memory::new();
        load(&mut memory, 0, 5, RW, &[]);
        load(&mut memory, 30, 6, RW, &[]);
        load(&mut memory, 60, 5, RW, &[]);
        let div = code(DIV, Width::W3, vec![d, a, b, Quantity(QtyDesc::Imm9(2))]);
        let mut vm = execute(memory, &div, PC);
        address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 5);

        let mut memory = Memory::new();
        load(&mut memory, 0, 6, RW, &[]);
        load(&mut memory, 30, 6, RW, &[]);
        load(&mut memory, 60, 5, RW, &[]);
        let mut vm = execute(memory, &div, PC);
        address_fault(&mut vm, PC, FaultKind::UnmappedMemory, 65);

        let fill = code(
            FILL,
            Width::W27,
            vec![d, Immediate(1), Quantity(QtyDesc::Imm27(H))],
        );
        let mut vm = execute(Memory::new(), &fill, PC);
        address_fault(&mut vm, PC, FaultKind::AddressOverflow, i128::from(H) + 1);
    }

    #[test]
    fn pc_relative_overflow_preserves_the_full_mathematical_address() {
        let high = code(JMP, Width::W27, vec![target(IndirectPcRelative27(H))]);
        let mut vm = execute(Memory::new(), &high, PC);
        address_fault(
            &mut vm,
            PC,
            FaultKind::AddressOverflow,
            i128::from(PC) + i128::from(H),
        );

        let low = code(JMP, Width::W27, vec![target(PcRelative9(-1))]);
        let mut vm = execute(Memory::new(), &low, -H);
        address_fault(&mut vm, -H, FaultKind::AddressOverflow, -i128::from(H) - 1);
    }

    #[test]
    fn jal_checks_target_return_destination_pointer_and_write_in_that_order() {
        let bad_target = target(IndirectAbsolute9(50));
        let good_target = target(Absolute9(100));
        let bad_destination = Addr(IndirectAbsolute9(150));
        let read_only_destination = Addr(Absolute9(0));
        for (destination, target, expected_kind, expected_address) in [
            (bad_destination, bad_target, FaultKind::UnmappedMemory, 50),
            (
                bad_destination,
                good_target,
                FaultKind::AddressOverflow,
                i128::from(H) + 1,
            ),
            (
                read_only_destination,
                good_target,
                FaultKind::AddressOverflow,
                i128::from(H) + 1,
            ),
        ] {
            let mut memory = Memory::new();
            load(&mut memory, 0, 27, R, &[1]);
            let jal = code(JAL, Width::W27, vec![destination, target]);
            let mut vm = at_upper_bound(memory, &jal);
            address_fault(
                &mut vm,
                H + 1 - jal.len() as i64,
                expected_kind,
                expected_address,
            );
            assert_eq!(vm.memory().read_int(0, Width::W27), Ok(1));
        }

        for (destination, expected_kind, expected_address) in [
            (bad_destination, FaultKind::UnmappedMemory, 150),
            (read_only_destination, FaultKind::AccessViolation, 0),
            (
                Addr(Absolute27(H)),
                FaultKind::AddressOverflow,
                i128::from(H) + 1,
            ),
        ] {
            let mut memory = Memory::new();
            load(&mut memory, 0, 27, R, &[1]);
            let jal = code(JAL, Width::W27, vec![destination, good_target]);
            let mut vm = execute(memory, &jal, PC);
            address_fault(&mut vm, PC, expected_kind, expected_address);
            assert_eq!(vm.memory().read_int(0, Width::W27), Ok(1));
        }
    }

    #[test]
    fn jal_reads_the_old_target_before_overwriting_its_pointer() {
        let destination = BANK_SIZE / 2;
        let old_target = -900;
        let jal = code(
            JAL,
            Width::W27,
            vec![
                Addr(Absolute27(destination)),
                target(IndirectAbsolute27(destination)),
            ],
        );
        let pc = -2;
        let mut memory = Memory::new();
        let pointer = encode_balanced_i64(old_target, 27).unwrap();
        load(&mut memory, destination, 1, RW, &pointer[..1]);
        load(&mut memory, destination + 1, 26, RW, &pointer[1..]);
        let mut vm = execute(memory, &jal, pc);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.pc(), old_target);
        assert_eq!(
            vm.memory().read_int(destination.into(), Width::W27),
            Ok(pc + jal.len() as i64)
        );
        vm.step();
        address_fault(
            &mut vm,
            old_target,
            FaultKind::UnmappedMemory,
            i128::from(old_target),
        );
    }

    fn branch(opcode: Opcode, width: Width, a: i64, b: i64, targets: [Operand; 3]) -> Vec<Trit> {
        let mut conditions = vec![Addr(Absolute27(a))];
        if opcode == BRCMP {
            conditions.push(Addr(Absolute27(b)));
        }
        conditions.extend(targets);
        code(opcode, width, conditions)
    }

    fn branch_data(opcode: Opcode, width: Width, direction: i64) -> Memory {
        let condition_width = if opcode == BR3 { Width::W1 } else { width };
        let value = if condition_width == Width::W1 {
            direction
        } else {
            2 * direction
        };
        let mut memory = Memory::new();
        let digits = encode_balanced_i64(value, condition_width.trits() as usize).unwrap();
        let a = BANK_SIZE / 2;
        load(&mut memory, a, 1, R, &digits[..1]);
        let remaining_perms = if opcode == BR3 { W } else { R };
        load(&mut memory, a + 1, 26, remaining_perms, &digits[1..]);
        load(&mut memory, -1, 27, R, &[]);
        memory
    }

    #[test]
    fn branches_select_all_three_directions_at_each_supported_width() {
        for opcode in [BR3, BRS, BRCMP] {
            let widths = [Width::W27, Width::W1, Width::W3, Width::W9];
            for &width in &widths[..if opcode == BR3 { 1 } else { widths.len() }] {
                for direction in -1..=1 {
                    let memory = branch_data(opcode, width, direction);
                    let targets = [
                        target(Absolute9(-50)),
                        target(Absolute9(50)),
                        target(Absolute9(100)),
                    ];
                    let code = branch(opcode, width, BANK_SIZE / 2, -1, targets);
                    let vm = execute(memory, &code, PC);
                    assert_eq!(vm.exec_state(), ExecState::Running);
                    assert_eq!(vm.pc(), [-50, 50, 100][(direction + 1) as usize]);
                }
            }
        }
    }

    #[test]
    fn branches_parse_only_the_selected_target_and_only_check_selected_next() {
        let a = BANK_SIZE / 2;
        let width = Width::W27;
        for opcode in [BR3, BRS, BRCMP] {
            let code = branch(
                opcode,
                width,
                a,
                -1,
                [
                    target(IndirectAbsolute9(600)),
                    target(PcRelative27(H)),
                    target(Absolute9(-30)),
                ],
            );
            for (direction, expected) in [
                (-1, Some((FaultKind::UnmappedMemory, 600))),
                (
                    0,
                    Some((FaultKind::AddressOverflow, i128::from(H) + i128::from(PC))),
                ),
                (1, None),
            ] {
                let mut vm = execute(branch_data(opcode, width, direction), &code, PC);
                if let Some((kind, address)) = expected {
                    address_fault(&mut vm, PC, kind, address);
                } else {
                    assert_eq!(vm.exec_state(), ExecState::Running);
                    assert_eq!(vm.pc(), -30);
                }
            }

            let code = branch(
                opcode,
                width,
                a,
                -1,
                [
                    Target(TargetDesc::Next),
                    target(IndirectAbsolute9(600)),
                    target(PcRelative9(-5)),
                ],
            );
            let mut vm = at_upper_bound(branch_data(opcode, width, -1), &code);
            let pc = H + 1 - code.len() as i64;
            address_fault(&mut vm, pc, FaultKind::AddressOverflow, i128::from(H) + 1);
            let vm = at_upper_bound(branch_data(opcode, width, 1), &code);
            assert_eq!(vm.exec_state(), ExecState::Running);
            assert_eq!(vm.pc(), pc - 5);
            let vm = execute(branch_data(opcode, width, -1), &code, PC);
            assert_eq!(vm.exec_state(), ExecState::Running);
            assert_eq!(vm.pc(), PC + code.len() as i64);
        }
    }

    #[test]
    fn branch_conditions_are_fully_decoded_and_resolved_before_data_reads() {
        let width = Width::W27;
        let targets = [Target(TargetDesc::Next); 3];
        let missing = Addr(Absolute9(450));
        let blocked = 500;
        for (second, kind, address) in [
            (
                Addr(IndirectAbsolute9(blocked)),
                FaultKind::AccessViolation,
                i128::from(blocked),
            ),
            (Addr(Absolute9(blocked)), FaultKind::UnmappedMemory, 450),
        ] {
            let mut memory = Memory::new();
            load(&mut memory, blocked.into(), 27, W, &[]);
            let mut operands = vec![missing, second];
            operands.extend(targets);
            let mut vm = execute(memory, &code(BRCMP, width, operands), PC);
            address_fault(&mut vm, PC, kind, address);
        }

        let memory = branch_data(BR3, width, -1);
        let code = branch(BR3, width, BANK_SIZE / 2, -1, targets);
        let truncated = &code[..code.len() - 1];
        let mut vm = execute(memory, truncated, PC);
        address_fault(
            &mut vm,
            PC,
            FaultKind::UnmappedMemory,
            i128::from(PC) + truncated.len() as i128,
        );
    }

    #[test]
    fn instructions_ending_at_h_only_check_sequential_pc_when_required() {
        let mut vm = at_upper_bound(Memory::new(), &system(HALT));
        assert_eq!(vm.exec_state(), ExecState::Halted);
        assert_eq!(vm.pc(), H - 5);
        assert_eq!(vm.step(), ExecState::Halted);

        let trap = code(TRAP, Width::W27, vec![Immediate(-H)]);
        let mut vm = at_upper_bound(Memory::new(), &trap);
        assert_fault(
            &mut vm,
            H + 1 - trap.len() as i64,
            FaultKind::SoftwareTrap,
            Some(FaultDetail::TrapCode(-H)),
        );

        let jmp = code(JMP, Width::W27, vec![target(Absolute9(0))]);
        let mut memory = Memory::new();
        load(&mut memory, 0, 27, RW, &[]);
        let mut vm = at_upper_bound(memory, &jmp);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.pc(), 0);
        vm.step();
        address_fault(&mut vm, 0, FaultKind::AccessViolation, 0);

        let mut vm = at_upper_bound(Memory::new(), &system(NOP));
        address_fault(
            &mut vm,
            H - 5,
            FaultKind::AddressOverflow,
            i128::from(H) + 1,
        );

        let fill = code(
            FILL,
            Width::W27,
            vec![
                Addr(Absolute9(0)),
                Immediate(13),
                Quantity(QtyDesc::Imm9(1)),
            ],
        );
        let mut memory = Memory::new();
        load(&mut memory, 0, 27, RW, &[-1]);
        let mut vm = at_upper_bound(memory, &fill);
        address_fault(
            &mut vm,
            H + 1 - fill.len() as i64,
            FaultKind::AddressOverflow,
            i128::from(H) + 1,
        );
        assert_eq!(vm.memory().read_int(0, Width::W27), Ok(-1));
    }

    #[test]
    fn self_modifying_code_uses_decoded_current_instruction_and_refetches_modified_trits() {
        let halt = system(HALT);
        let patch = |destination| {
            code(
                COPY,
                Width::W27,
                vec![
                    Addr(Absolute9(destination)),
                    Addr(Absolute9(0)),
                    Quantity(QtyDesc::Imm9(halt.len() as i16)),
                ],
            )
        };
        let first = patch(PC as i16);
        let second_pc = PC + first.len() as i64;
        let trap_pc = second_pc + first.len() as i64;
        let second = patch(trap_pc as i16);
        let trap = code(TRAP, Width::W27, vec![Immediate(19)]);
        let program = [first, second, trap].concat();
        let mut memory = Memory::new();
        load(&mut memory, 0, halt.len() as i64, R, &halt);
        load(&mut memory, PC, program.len() as i64, RWX, &program);
        let mut vm = Vm::new(memory, PC);
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(vm.pc(), second_pc);
        assert_eq!(vm.inspect_memory(PC.into(), halt.len()), Ok(halt.clone()));
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(vm.pc(), trap_pc);
        assert_eq!(vm.inspect_memory(trap_pc.into(), halt.len()), Ok(halt));
        assert_eq!(vm.step(), ExecState::Halted);
        assert_eq!(vm.pc(), trap_pc);
        assert_eq!(vm.fault(), None);
    }

    #[test]
    fn host_reads_mapped_memory_independently_of_guest_permissions() {
        let mut memory = Memory::new();
        load(&mut memory, -2, 2, W, &[1, -1]);
        load(&mut memory, 0, 2, X, &[0, 1]);
        let mut vm = Vm::new(memory, PC);
        vm.memory_mut().write_trit(-2, -1).unwrap();
        assert_eq!(vm.inspect_memory(-2, 4), Ok(vec![-1, -1, 0, 1]));
        assert_eq!(
            vm.memory().read_trit(-2),
            Err(MemoryError::AccessViolation(-2))
        );
        assert_eq!(
            vm.inspect_memory(-2, 5),
            Err(MemoryError::UnmappedMemory(2))
        );
        assert_eq!(vm.inspect_memory(0, 0), Err(MemoryError::InvalidLength(0)));
        assert_eq!(
            vm.inspect_memory(i128::from(H), 2),
            Err(MemoryError::AddressOverflow(i128::from(H) + 1))
        );
    }

    #[test]
    fn enable_profiling_tracks_exact_counts_in_round_robin_and_parallel_modes() {
        let child_pc = 120_000i64;
        let parent_code = [
            code(
                SPAWN,
                Width::W27,
                vec![
                    Addr(Absolute9(0)),
                    Target(TargetDesc::Addr(Absolute27(child_pc))),
                    Addr(Absolute9(27)),
                ],
            ),
            code(
                FILL,
                Width::W1,
                vec![
                    Addr(Absolute9(100)),
                    Immediate(1),
                    Quantity(QtyDesc::Imm9(1)),
                ],
            ),
            code(
                JOIN,
                Width::W27,
                vec![Addr(Absolute9(54)), Addr(Absolute9(0))],
            ),
            code(
                FILL,
                Width::W1,
                vec![
                    Addr(Absolute27(200_000)),
                    Immediate(1),
                    Quantity(QtyDesc::Imm27(2 * BANK_SIZE + 1)),
                ],
            ),
            system(HALT),
        ]
        .concat();
        let child_code = [
            code(
                FILL,
                Width::W1,
                vec![
                    Addr(Absolute27(150_000)),
                    Immediate(1),
                    Quantity(QtyDesc::Imm9(1)),
                ],
            ),
            system(HALT),
        ]
        .concat();

        let make_vm = |mode| {
            let mut memory = Memory::new();
            load(&mut memory, 0, 200, RW, &[0; 200]);
            load(&mut memory, 150_000, 100, RW, &[0; 100]);
            memory
                .map_region(200_000, 2 * BANK_SIZE + 1, RW, true)
                .unwrap();
            load(&mut memory, PC, parent_code.len() as i64, X, &parent_code);
            load(
                &mut memory,
                child_pc,
                child_code.len() as i64,
                X,
                &child_code,
            );
            Vm::with_schedule_mode(memory, PC, mode)
        };

        let mut vm_off = make_vm(ScheduleMode::RoundRobin);
        assert!(vm_off.profile().is_none());
        assert_eq!(vm_off.run(), ExecState::Halted);
        assert!(vm_off.profile().is_none());

        for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
            let mut vm = make_vm(mode);
            vm.enable_profiling(true);
            assert_eq!(vm.run(), ExecState::Halted);
            let prof = vm.profile().expect("profiling enabled");
            assert_eq!(prof.total_instructions, 7);
            assert_eq!(prof.opcode_counts[FILL as usize], 3);
            assert_eq!(prof.opcode_counts[HALT as usize], 2);
            assert_eq!(prof.opcode_counts[SPAWN as usize], 1);
            assert_eq!(prof.opcode_counts[JOIN as usize], 1);
            assert_eq!(prof.top_opcodes(2), vec![(FILL, 3), (HALT, 2)]);
            assert_eq!(prof.top_pcs(1)[0].1, 1);
            if mode == ScheduleMode::BankParallel {
                assert!(vm.parallel_batches_executed() >= 1);
                assert!(vm.single_instruction_parallel_runs() >= 1);
            }
            vm.enable_profiling(false);
            assert!(vm.profile().is_none());
        }
    }

    #[test]
    fn tracing_and_max_steps_stop_cleanly_in_both_schedule_modes() {
        let child_pc = 120_000i64;
        let spawn = code(
            SPAWN,
            Width::W27,
            vec![
                Addr(Absolute9(0)),
                target(Absolute27(child_pc)),
                Addr(Absolute9(27)),
            ],
        );
        let parent_loop_pc = PC + spawn.len() as i64;
        let parent_code = [
            spawn,
            code(JMP, Width::W27, vec![target(Absolute27(parent_loop_pc))]),
        ]
        .concat();
        let loop_code = code(JMP, Width::W27, vec![target(Absolute27(child_pc))]);

        let make_two_controller_vm = |mode| {
            let mut memory = Memory::new();
            load(&mut memory, 0, 60, RW, &[0; 60]);
            load(&mut memory, PC, parent_code.len() as i64, X, &parent_code);
            load(&mut memory, child_pc, loop_code.len() as i64, X, &loop_code);
            Vm::with_schedule_mode(memory, PC, mode)
        };

        for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
            let mut vm = make_two_controller_vm(mode);
            vm.enable_tracing(4);
            vm.set_max_steps(Some(7));
            assert_eq!(vm.run(), ExecState::Running);
            assert!(vm.step_limit_reached());
            assert_eq!(vm.executed_steps(), 7);
            assert_eq!(vm.trace_total(), 7);
            assert_eq!(vm.trace_events().len(), 4);
            assert_eq!(vm.trace_events()[0].step, 1);
            assert_eq!(vm.trace_events()[0].opcode, SPAWN);
        }
    }
}
