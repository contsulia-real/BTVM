//! BTVM controller state and instruction scheduling.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::backend::{
    BackendCaps, BackendConfig, GpuBudget, VectorBackend, build_vector_backend, resolve_caps,
};
use crate::core::{H, Trit};
use crate::host::{Host, MemoryHost};
use crate::isa::{OPCODE_SPECS, Opcode};
use crate::memory::{Memory, MemoryError};
use crate::tcim;
use crate::tef::{TefError, TefProgram};
use crate::worker_pool::WorkerPool;

mod backtrace;
mod dyna_loader;
mod dyna_rt;
mod fast;
#[cfg(feature = "jit")]
mod jit_bridge;
mod region_cache;
mod scheduler;
mod syscall;
mod syscall_gui;
mod syscall_net;
mod syscall_quic;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_control;

pub use backtrace::BacktraceFrame;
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingIo {
    pub deadline_ns: Option<i128>,
}

#[derive(Debug)]
pub struct Controller {
    id: i64,
    pub(super) fp: i64,
    pub(super) pc: i64,
    pub(super) exec: ExecState,
    fault: Option<Fault>,
    pub(super) joining: Option<PendingJoin>,
    pub(super) waiting_io: Option<PendingIo>,
    pub(super) io_deadline_ns: Option<i128>,
}

impl Controller {
    pub(super) fn new(id: i64, pc: i64, fp: i64) -> Self {
        Self {
            id,
            fp,
            pc,
            exec: ExecState::Running,
            fault: None,
            joining: None,
            waiting_io: None,
            io_deadline_ns: None,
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

    pub fn is_joining(&self) -> bool {
        self.joining.is_some()
    }

    pub fn is_waiting_io(&self) -> bool {
        self.waiting_io.is_some()
    }

    pub fn is_waiting(&self) -> bool {
        self.joining.is_some() || self.waiting_io.is_some()
    }

    pub(super) fn is_ready(&self) -> bool {
        self.exec == ExecState::Running && !self.is_waiting()
    }

    pub(super) fn fail(&mut self, fault: Fault) {
        self.exec = ExecState::Faulted;
        self.fault = Some(fault);
        self.joining = None;
        self.waiting_io = None;
        self.io_deadline_ns = None;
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
pub(super) struct TraceBuffer {
    limit: usize,
    total: u64,
    events: Vec<TraceEvent>,
}

impl TraceBuffer {
    #[inline]
    pub(super) fn record(&mut self, step: u64, controller_id: i64, pc: i64, opcode: Opcode) {
        self.total += 1;
        if self.events.len() < self.limit {
            self.events.push(TraceEvent {
                step,
                controller_id,
                pc,
                opcode,
            });
        }
    }
}

pub struct Vm {
    pub(super) memory: Arc<Memory>,
    pub(super) host: Box<dyn Host>,
    pub(super) pool: WorkerPool,
    pub(super) backend_config: BackendConfig,
    pub(super) vector_backend: Arc<dyn VectorBackend>,
    #[cfg(feature = "jit")]
    jit_state: jit_bridge::VmJitState,
    pub(super) decode_cache: tcim::DecodeCache,
    pub(super) block_cache: tcim::BlockCache,
    pub(super) single_runs: u64,
    pub(super) controllers: Vec<Controller>,
    pub(super) mode: ScheduleMode,
    pub(super) cursor: usize,
    pub(super) parallel_batches: u64,
    pub(super) largest_batch: usize,
    pub(super) exit_code: Option<i64>,
    pub(super) syscalls_executed: u64,
    profile: Option<ExecutionProfile>,
    trace: Option<TraceBuffer>,
    pub(super) max_steps: Option<u64>,
    pub(super) executed_steps: u64,
    pub(super) step_limit_reached: bool,
    dyna_libs: BTreeMap<i64, dyna_rt::LoadedDynaLib>,
    dyna_by_key: HashMap<String, i64>,
    opening_dyna_keys: HashSet<String>,
    dyna_load_order: Vec<i64>,
    dyna_fini_ran: bool,
    next_dyna_handle: i64,
}

impl Vm {
    pub fn load(program: &TefProgram) -> Result<Self, TefError> {
        program.load_vm()
    }

    pub fn load_with_host(program: &TefProgram, host: Box<dyn Host>) -> Result<Self, TefError> {
        let mut vm = Self::with_host(
            program.to_memory()?,
            program.entry,
            ScheduleMode::default(),
            host,
        );
        let identity = crate::perm::ProgramIdentity::from_program(program);
        vm.host.set_program_identity(Some(identity));
        vm.link_program_dyna(program)?;
        Ok(vm)
    }

    pub fn new(memory: Memory, entry: i64) -> Self {
        Self::with_schedule_mode(memory, entry, ScheduleMode::default())
    }

    pub fn with_schedule_mode(memory: Memory, entry: i64, mode: ScheduleMode) -> Self {
        Self::with_host(memory, entry, mode, Box::new(MemoryHost::new()))
    }

    pub fn with_host(memory: Memory, entry: i64, mode: ScheduleMode, host: Box<dyn Host>) -> Self {
        let backend_config = BackendConfig::auto();
        Self {
            memory: Arc::new(memory),
            host,
            pool: WorkerPool::default(),
            backend_config,
            vector_backend: build_vector_backend(backend_config),
            #[cfg(feature = "jit")]
            jit_state: jit_bridge::VmJitState::new(
                backend_config.enable_jit,
                backend_config.jit_threshold,
                backend_config.jit_max_regions,
            ),
            decode_cache: tcim::DecodeCache::new(),
            block_cache: tcim::BlockCache::new(),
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
            dyna_libs: BTreeMap::new(),
            dyna_by_key: HashMap::new(),
            opening_dyna_keys: HashSet::new(),
            dyna_load_order: Vec::new(),
            dyna_fini_ran: false,
            next_dyna_handle: 1,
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
    pub(super) fn record_execution(&mut self, controller_id: i64, pc: i64, opcode: Opcode) {
        self.executed_steps += 1;
        if let Some(ref mut profile) = self.profile {
            profile.record(pc, opcode);
        }
        if let Some(ref mut trace) = self.trace {
            trace.record(self.executed_steps, controller_id, pc, opcode);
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

    pub fn backend_config(&self) -> BackendConfig {
        self.backend_config
    }

    pub fn set_backend_config(&mut self, config: BackendConfig) {
        if self.vector_backend.has_any_device_state() {
            self.vector_backend.invalidate_device_cache(&self.memory);
        }
        self.backend_config = config;
        self.vector_backend = build_vector_backend(config);
        #[cfg(feature = "jit")]
        self.jit_state.reconfigure(
            config.enable_jit,
            config.jit_threshold,
            config.jit_max_regions,
        );
    }

    pub fn backend_caps(&self) -> BackendCaps {
        resolve_caps(self.backend_config)
    }

    /// Returns the shared cooperative GPU budget & telemetry controller if GPU acceleration is enabled.
    pub fn gpu_budget(&self) -> Option<Arc<GpuBudget>> {
        self.vector_backend.gpu_budget()
    }

    /// Submits any deferred GPU compute commands without waiting for readback.
    pub fn flush_gpu_commands(&self) {
        self.vector_backend.flush_gpu_commands();
    }

    /// Evicts resident GPU buffers down to `target_bytes` (`0` frees all resident & scratch VRAM).
    pub fn trim_gpu_vram(&self, target_bytes: u64) {
        self.vector_backend
            .trim_gpu_vram(&self.memory, target_bytes);
    }

    /// Replaces the VM's vector backend directly while keeping device/host memory coherent.
    pub fn set_vector_backend(&mut self, backend: Arc<dyn VectorBackend>) {
        if self.vector_backend.has_any_device_state() {
            self.vector_backend.invalidate_device_cache(&self.memory);
        }
        self.vector_backend = backend;
    }

    /// Attaches a host/game-engine-owned `GpuEngine` (shared `wgpu::Device` + `wgpu::Queue`) and
    /// `GpuBudget` directly to this VM, avoiding duplicate GPU context creation.
    #[cfg(feature = "gpu")]
    pub fn attach_shared_gpu(
        &mut self,
        engine: Arc<btvm_gpu::GpuEngine>,
        extra_usages: btvm_gpu::wgpu::BufferUsages,
        budget: Arc<GpuBudget>,
    ) -> Arc<crate::backend::GpuBackend> {
        let mut cpu_cfg = self.backend_config;
        cpu_cfg.enable_gpu = false;
        let cpu = build_vector_backend(cpu_cfg);
        self.backend_config.enable_gpu = true;
        self.backend_config.gpu_vram_budget_bytes = budget.max_resident_bytes();
        self.backend_config.gpu_max_resident_spans = budget.max_resident_spans();
        let gpu = Arc::new(crate::backend::GpuBackend::with_shared_engine(
            cpu,
            self.backend_config.gpu_min_elements,
            self.backend_config.policy == crate::backend::BackendPolicy::Gpu,
            engine,
            extra_usages,
            budget,
        ));
        let handle = Arc::clone(&gpu);
        self.set_vector_backend(gpu);
        handle
    }

    /// Returns the underlying `GpuBackend` adapter if GPU acceleration is enabled on this VM.
    #[cfg(feature = "gpu")]
    pub fn gpu_backend(&self) -> Option<&crate::backend::GpuBackend> {
        self.vector_backend
            .as_any()
            .and_then(|any| any.downcast_ref::<crate::backend::GpuBackend>())
    }

    /// Borrows an already GPU-resident `W27` span without flushing to CPU memory.
    #[cfg(feature = "gpu")]
    pub fn borrow_gpu_buffer(
        &self,
        start: i64,
        count: usize,
    ) -> Result<Option<btvm_gpu::ResidentBufferView>, String> {
        let Some(gpu) = self.gpu_backend() else {
            return Ok(None);
        };
        gpu.borrow_resident_buffer(&self.memory, start, count)
    }

    /// Ensures a `W27` span is uploaded/resident on the GPU and returns a zero-copy handle.
    #[cfg(feature = "gpu")]
    pub fn ensure_gpu_buffer(
        &self,
        start: i64,
        count: usize,
    ) -> Result<btvm_gpu::ResidentBufferView, String> {
        let gpu = self
            .gpu_backend()
            .ok_or_else(|| "GPU backend is not enabled on this Vm".to_string())?;
        gpu.ensure_resident_buffer(&self.memory, start, count)
    }

    /// Registers an externally produced `wgpu::Buffer` as a resident BTVM `W27` span without
    /// downloading it through CPU memory.
    #[cfg(feature = "gpu")]
    pub fn import_gpu_buffer(
        &self,
        start: i64,
        count: usize,
        buffer: btvm_gpu::wgpu::Buffer,
        dirty_on_device: bool,
    ) -> Result<(), String> {
        let gpu = self
            .gpu_backend()
            .ok_or_else(|| "GPU backend is not enabled on this Vm".to_string())?;
        gpu.import_resident_buffer(&self.memory, start, count, buffer, dirty_on_device)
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

    pub(super) fn sync_device_memory(&self) {
        if self.vector_backend.has_dirty_device_state() {
            self.vector_backend.flush_device_to_host(&self.memory);
        }
    }

    pub fn memory(&self) -> &Memory {
        self.sync_device_memory();
        &self.memory
    }

    pub fn memory_mut(&mut self) -> &mut Memory {
        if self.vector_backend.has_any_device_state() {
            self.vector_backend.invalidate_device_cache(&self.memory);
        }
        let memory = Self::exclusive(&mut self.memory);
        memory.bump_code_epoch();
        memory
    }

    pub(super) fn exclusive(memory: &mut Arc<Memory>) -> &mut Memory {
        Arc::get_mut(memory).expect("no active workers outside execution")
    }

    /// Reads a nonempty mapped interval for the host, independent of guest permissions.
    pub fn inspect_memory(&self, start: i128, len: usize) -> Result<Vec<Trit>, MemoryError> {
        self.sync_device_memory();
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

    /// Executes one ready controller's instruction in round-robin order.
    pub fn step(&mut self) -> ExecState {
        self.schedule(ScheduleMode::RoundRobin);
        self.exec_state()
    }

    /// Executes one instruction in round-robin order, returning `true` if progress occurred.
    pub fn step_one(&mut self) -> bool {
        if let Some(limit) = self.max_steps
            && self.executed_steps >= limit
        {
            if self.exec_state() == ExecState::Running {
                self.step_limit_reached = true;
            }
            self.flush_gpu_commands();
            self.run_dyna_fini_all();
            return false;
        }
        let progressed = self.schedule(ScheduleMode::RoundRobin);
        if !progressed {
            self.flush_gpu_commands();
            self.run_dyna_fini_all();
        }
        progressed
    }

    pub fn decode_instruction_at(&self, pc: i64) -> Option<(crate::isa::Instruction, usize)> {
        let mut cursor = i128::from(pc);
        crate::isa::decode_instruction(&mut |len| {
            let slice = self.inspect_memory(cursor, len)?;
            cursor += len as i128;
            Ok::<Vec<Trit>, MemoryError>(slice)
        })
        .ok()
    }

    pub fn run(&mut self) -> ExecState {
        loop {
            if self.controllers.len() == 1
                && self.controllers[0].is_ready()
                && !self.memory.has_writable_exec()
                && !self.has_deferred_dyna_close()
                && !(self.vector_backend.has_any_device_state()
                    && tcim::next_is_gpu_resident(
                        Self::exclusive(&mut self.memory),
                        &mut self.decode_cache,
                        self.controllers[0].pc,
                    ))
            {
                match self.run_fast_loop() {
                    fast::FastExit::Done | fast::FastExit::StepLimit => break,
                    fast::FastExit::Fallback => {}
                }
            }
            if let Some(limit) = self.max_steps
                && self.executed_steps >= limit
            {
                if self.exec_state() == ExecState::Running {
                    self.step_limit_reached = true;
                }
                break;
            }
            if !self.schedule(self.mode) {
                break;
            }
        }
        self.flush_gpu_commands();
        self.run_dyna_fini_all();
        self.exec_state()
    }
}
