//! Address generation, range validation, and memory-to-memory execution.

use crate::core::BANK_SIZE;
use crate::worker_pool::{Task, WorkerPool};
use std::ops::{Range, RangeInclusive};
use std::sync::{Arc, Mutex, OnceLock};

use crate::btf::{self, DecodedFloat, FloatFormat, FloatFormat::*};
use crate::core::{self, Trit, Width, H};
use crate::isa::{
    decode_instruction_into, AddrDesc, DecodeError, DecodedInstruction, InstructionMode,
    InstructionMode::*, Opcode, Operand, QtyDesc, TargetDesc,
};
use crate::memory::{AccessKind, Memory};
use crate::vm::{Controller, ExecState, Fault, FaultDetail, FaultKind, PendingJoin};

#[derive(Clone, Copy)]
pub(crate) enum Control {
    Continue(i64),
    Halt,
    SetFp {
        fp: i64,
        next_pc: i64,
    },
    Spawn {
        target: i64,
        fp: i64,
        next_pc: i64,
    },
    BlockJoin(PendingJoin),
    Syscall {
        resp_addr: i64,
        req: [i64; 5],
        next_pc: i64,
    },
}

#[derive(Clone, Copy)]
struct BankRanges<const CAP: usize> {
    items: [(i64, i64); CAP],
    len: u8,
}

impl<const CAP: usize> BankRanges<CAP> {
    const fn new() -> Self {
        Self {
            items: [(0, 0); CAP],
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, range: RangeInclusive<i64>) {
        let idx = self.len as usize;
        assert!(idx < CAP, "BankRanges capacity {CAP} exceeded");
        self.items[idx] = (*range.start(), *range.end());
        self.len += 1;
    }

    #[inline]
    fn as_slice(&self) -> &[(i64, i64)] {
        &self.items[..self.len as usize]
    }
}

pub(crate) struct Plan {
    pub pc: i64,
    pub opcode: Opcode,
    pub control: Control,
    operation: Operation,
    read_banks: BankRanges<16>,
    write_banks: BankRanges<4>,
    pub writes_exec_region: bool,
    is_lifecycle: bool,
}

#[derive(Default)]
enum Operation {
    #[default]
    None,
    Scalars {
        entries: [(Span, Option<i64>); 3],
        len: u8,
    },
    Data(DataPlan),
}

const DECODE_CACHE_SIZE: usize = 4096;

#[derive(Clone, Copy)]
struct DecodeCacheEntry {
    pc: i64,
    epoch: u64,
    instr: DecodedInstruction,
}

impl DecodeCacheEntry {
    const EMPTY: Self = Self {
        pc: 0,
        epoch: 0,
        instr: DecodedInstruction::DUMMY,
    };
}

pub(crate) struct DecodeCache {
    entries: Box<[DecodeCacheEntry; DECODE_CACHE_SIZE]>,
}

impl Default for DecodeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DecodeCache {
    pub(crate) fn new() -> Self {
        let boxed = vec![DecodeCacheEntry::EMPTY; DECODE_CACHE_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("fixed cache capacity"));
        Self { entries: boxed }
    }

    #[inline(always)]
    fn slot_index(pc: i64) -> usize {
        ((pc as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as usize
    }

    #[inline(always)]
    fn get(&self, pc: i64, epoch: u64) -> Option<&DecodedInstruction> {
        let entry = &self.entries[Self::slot_index(pc)];
        (entry.epoch == epoch && entry.pc == pc).then_some(&entry.instr)
    }

    #[inline(always)]
    fn insert(&mut self, pc: i64, epoch: u64, instr: DecodedInstruction) {
        self.entries[Self::slot_index(pc)] = DecodeCacheEntry { pc, epoch, instr };
    }
}

#[derive(Clone, Copy)]
struct DataPlan {
    opcode: Opcode,
    mode: InstructionMode,
    spans: [Span; 5],
    span_count: usize,
    output_count: usize,
    count: i64,
    immediate: i64,
    shift: u64,
}

const TRIT_CHUNK: usize = 2048;
const ELEMENT_CHUNK: usize = 64;

impl Operation {
    fn write_spans(&self) -> impl Iterator<Item = Span> + '_ {
        let (scalars, vector) = match self {
            Self::None => (&[][..], &[][..]),
            Self::Scalars { entries, len } => (&entries[..*len as usize], &[][..]),
            Self::Data(data) => (&[][..], &data.spans[..data.output_count]),
        };
        scalars
            .iter()
            .map(|&(span, _)| span)
            .chain(vector.iter().copied())
    }
}

impl Plan {
    pub(crate) fn requires_serial(&self) -> bool {
        self.is_lifecycle || self.writes_exec_region
    }

    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        #[inline]
        fn overlap(a: (i64, i64), b: (i64, i64)) -> bool {
            a.0 <= b.1 && b.0 <= a.1
        }

        let self_w = self.write_banks.as_slice();
        let self_r = self.read_banks.as_slice();
        let other_w = other.write_banks.as_slice();
        let other_r = other.read_banks.as_slice();

        self_w
            .iter()
            .any(|&a| other_r.iter().chain(other_w.iter()).any(|&b| overlap(a, b)))
            || self_r
                .iter()
                .any(|&a| other_w.iter().any(|&b| overlap(a, b)))
    }

    pub(crate) fn commit_sharded(&self, memory: &mut Arc<Memory>, pool: &mut WorkerPool) -> bool {
        let Operation::Data(data) = &self.operation else {
            return false;
        };
        let lanes = data.shard_limit();
        if lanes < 2 {
            return false;
        }
        let lanes = lanes.min(pool.capacity() as i64);
        if lanes < 2 {
            return false;
        }

        let exclusive = Arc::get_mut(memory).expect("no active workers outside execution");

        let table = data.snapshot_table(&mut MemoryAccess::Exclusive(exclusive));
        let partials = data
            .is_reduction()
            .then(|| Arc::new(Mutex::new(Vec::with_capacity(lanes as usize))));
        let mut tasks = Vec::with_capacity(lanes as usize);
        for i in 0..lanes {
            let shard = data.slice(i * data.count / lanes..(i + 1) * data.count / lanes);
            let memory = Arc::clone(memory);
            let partials = partials.clone();
            tasks.push(Box::new(move || {
                let mut access = MemoryAccess::Shared(&memory);
                if let Some(partials) = partials {
                    let sum = shard.partial_sum(&mut access);
                    partials.lock().unwrap().push(sum);
                } else {
                    shard.commit_elements(&mut access, table.as_ref());
                }
            }) as Task);
        }
        pool.execute(tasks);
        if let Some(partials) = partials {
            let output = data.spans[0];
            let total = partials
                .lock()
                .unwrap()
                .iter()
                .copied()
                .map(i128::from)
                .sum();
            let sum = core::reduce_balanced(total, output.element_trits as u32);
            let memory = Arc::get_mut(memory).expect("no active workers outside execution");
            output.write(&mut MemoryAccess::Exclusive(memory), 0, sum);
        }
        true
    }

    pub(crate) fn commit(&self, mut memory: MemoryAccess<'_>) {
        match &self.operation {
            Operation::None => {}
            Operation::Scalars { entries, len } => {
                for &(span, value) in &entries[..*len as usize] {
                    if let Some(value) = value {
                        span.write(&mut memory, 0, value);
                    }
                }
            }
            Operation::Data(data) => data.commit(&mut memory),
        }
    }
}

pub(crate) enum MemoryAccess<'a> {
    Exclusive(&'a mut Memory),
    Shared(&'a Memory),
}

impl MemoryAccess<'_> {
    fn read_int(&mut self, start: i64, width: Width) -> i64 {
        match self {
            Self::Exclusive(memory) => memory.read_int_exclusive_unchecked(start, width),
            Self::Shared(memory) => memory.read_int_unchecked(start, width),
        }
    }

    fn has_bank(&mut self, address: i64) -> bool {
        match self {
            Self::Exclusive(m) => m.has_bank_exclusive(address),
            Self::Shared(m) => m.has_bank(address),
        }
    }

    fn read_blocks(&mut self, address: i64, dst: &mut [u8]) {
        match self {
            Self::Exclusive(m) => m.read_blocks_exclusive(address, dst),
            Self::Shared(m) => m.read_blocks(address, dst),
        }
    }

    fn read_into(&mut self, start: i64, trits: &mut [Trit]) {
        match self {
            Self::Exclusive(memory) => memory.read_trits_into_exclusive_unchecked(start, trits),
            Self::Shared(memory) => memory.read_trits_into_unchecked(start, trits),
        }
    }

    fn read_array<const L: usize>(&mut self, start: i64) -> [Trit; L] {
        let mut trits = [0; L];
        self.read_into(start, &mut trits);
        trits
    }

    fn write_trit(&mut self, start: i64, value: Trit) {
        match self {
            Self::Exclusive(memory) => memory.write_trit_unchecked(start, value),
            Self::Shared(memory) => memory.write_trit_shared_unchecked(start, value),
        }
    }

    fn write_int(&mut self, start: i64, width: Width, value: i64) {
        match self {
            Self::Exclusive(memory) => memory.write_int_unchecked(start, width, value),
            Self::Shared(memory) => memory.write_int_shared_unchecked(start, width, value),
        }
        .expect("instruction result fits its output width");
    }

    fn write_trits(&mut self, start: i64, trits: &[Trit]) {
        match self {
            Self::Exclusive(memory) => memory.write_trits_unchecked(start, trits),
            Self::Shared(memory) => memory.write_trits_shared_unchecked(start, trits),
        }
    }
}

pub(crate) fn plan(
    memory: &mut Memory,
    cache: &mut DecodeCache,
    controllers: &[Controller],
    index: usize,
    track_banks: bool,
) -> Result<Plan, Fault> {
    let pc = controllers[index].pc();
    let epoch = memory.code_epoch();
    let instruction = if let Some(&cached) = cache.get(pc, epoch) {
        cached
    } else {
        let mut cursor = i128::from(pc);
        let decoded = decode_instruction_into(&mut |buf| {
            memory.check_range(cursor, buf.len() as i128, AccessKind::Exec)?;
            memory.read_trits_into_exclusive_unchecked(cursor as i64, buf);
            cursor += buf.len() as i128;
            Ok(())
        })
        .map_err(|error| match error {
            DecodeError::Fetch(error) => Fault::from_memory(pc, error),
            DecodeError::IllegalInstruction => Fault {
                kind: FaultKind::IllegalInstruction,
                pc,
                detail: None,
            },
        })?;
        cache.insert(pc, epoch, decoded);
        decoded
    };
    let len = instruction.len;
    let check_smc = memory.has_writable_exec();
    let mut planner = Planner {
        memory,
        fp: controllers[index].fp(),
        pc,
        len,
        read_banks: track_banks.then(BankRanges::new),
        operation: Operation::None,
    };
    planner.track_read(pc, len as i64);
    let control = planner.instruction(&instruction, controllers, index)?;
    let mut write_banks = BankRanges::new();
    let mut writes_exec_region = false;
    if track_banks || check_smc {
        for span in planner.operation.write_spans() {
            if track_banks {
                write_banks.push(Memory::bank_range(span.start, span.len));
            }
            if check_smc {
                writes_exec_region |= planner.memory.intersects_exec_region(span.start, span.len);
            }
        }
    }
    Ok(Plan {
        pc,
        opcode: instruction.opcode,
        control,
        operation: planner.operation,
        read_banks: planner.read_banks.unwrap_or_else(BankRanges::new),
        write_banks,
        writes_exec_region,
        is_lifecycle: matches!(
            instruction.opcode,
            Opcode::SPAWN | Opcode::JOIN | Opcode::SYSCALL
        ),
    })
}

struct Planner<'a> {
    fp: i64,
    memory: &'a mut Memory,
    pc: i64,
    len: usize,
    read_banks: Option<BankRanges<16>>,
    operation: Operation,
}

impl Planner<'_> {
    fn instruction(
        &mut self,
        instruction: &DecodedInstruction,
        controllers: &[Controller],
        index: usize,
    ) -> Result<Control, Fault> {
        use Opcode::*;
        use Operand::{Addr, Immediate, Target};

        let next = match (instruction.opcode, instruction.operands()) {
            (JMP, [Target(target)]) => self.target(*target)?,
            (JAL, [Addr(destination), Target(target)]) => {
                let target = self.target(*target)?;
                let next_pc = self.next_pc()?;
                let destination = Span::scalar(self.address(*destination)?, Width::W27);
                self.check(destination, AccessKind::Write)?;
                self.scalar_write(destination, next_pc);
                target
            }
            (SPAWN, [Addr(destination), Target(target), Addr(frame)]) => {
                return self.spawn(*destination, *target, *frame, controllers.len() as i64);
            }
            (SETFP, [Addr(frame)]) => {
                return Ok(Control::SetFp {
                    fp: self.address(*frame)?,
                    next_pc: self.next_pc()?,
                });
            }
            (BR3 | BRS | BRCMP, [conditions @ .., Target(neg), Target(zero), Target(pos)]) => {
                let width = if instruction.opcode == BR3 {
                    Width::W1
                } else {
                    instruction.mode.int_width()
                };
                let direction = self.branch_direction(conditions, width)?;
                self.target([*neg, *zero, *pos][(direction + 1) as usize])?
            }
            (NOP | YIELD, []) => self.next_pc()?,
            (HALT, []) => return Ok(Control::Halt),
            (TRAP, [Immediate(code)]) => {
                return Err(self.fault(FaultKind::SoftwareTrap, Some(FaultDetail::TrapCode(*code))));
            }
            (SYSCALL, [Addr(resp), Addr(req)]) => {
                let resp_span = Span::new(self.address(*resp)?, Int(Width::W27), 3);
                let req_span = Span::new(self.address(*req)?, Int(Width::W27), 5);
                self.check(resp_span, AccessKind::Write)?;
                self.check(req_span, AccessKind::Read)?;
                let next_pc = self.next_pc()?;
                let mut memory = MemoryAccess::Exclusive(self.memory);
                let words = [
                    req_span.read(&mut memory, 0),
                    req_span.read(&mut memory, 1),
                    req_span.read(&mut memory, 2),
                    req_span.read(&mut memory, 3),
                    req_span.read(&mut memory, 4),
                ];
                return Ok(Control::Syscall {
                    resp_addr: resp_span.start,
                    req: words,
                    next_pc,
                });
            }
            (CAS, [Addr(dold), Addr(dstatus), Addr(a), Addr(e), Addr(v)]) => {
                let dold = Span::scalar(self.address(*dold)?, Width::W27);
                let dstatus = Span::scalar(self.address(*dstatus)?, Width::W1);
                let a = Span::scalar(self.address(*a)?, Width::W27);
                let e = Span::scalar(self.address(*e)?, Width::W27);
                let v = Span::scalar(self.address(*v)?, Width::W27);
                self.check(dold, AccessKind::Write)?;
                self.check(dstatus, AccessKind::Write)?;
                self.check(a, AccessKind::Read)?;
                self.check(a, AccessKind::Write)?;
                self.check(e, AccessKind::Read)?;
                self.check(v, AccessKind::Read)?;
                if dold.overlaps(dstatus) || dold.overlaps(a) || dstatus.overlaps(a) {
                    return Err(self.fault(FaultKind::IllegalOperand, None));
                }
                let next_pc = self.next_pc()?;
                let mut memory = MemoryAccess::Exclusive(self.memory);
                let old = a.read(&mut memory, 0);
                let expected = e.read(&mut memory, 0);
                let value = v.read(&mut memory, 0);
                let equal = old == expected;
                self.operation = Operation::Scalars {
                    entries: [
                        (dold, Some(old)),
                        (a, equal.then_some(value)),
                        (dstatus, Some(if equal { 1 } else { -1 })),
                    ],
                    len: 3,
                };
                next_pc
            }
            (XCHG, [Addr(dold), Addr(a), Addr(v)]) => {
                let dold = Span::scalar(self.address(*dold)?, Width::W27);
                let a = Span::scalar(self.address(*a)?, Width::W27);
                let v = Span::scalar(self.address(*v)?, Width::W27);
                self.check(dold, AccessKind::Write)?;
                self.check(a, AccessKind::Read)?;
                self.check(a, AccessKind::Write)?;
                self.check(v, AccessKind::Read)?;
                if dold.overlaps(a) {
                    return Err(self.fault(FaultKind::IllegalOperand, None));
                }
                let next_pc = self.next_pc()?;
                let mut memory = MemoryAccess::Exclusive(self.memory);
                let old = a.read(&mut memory, 0);
                let value = v.read(&mut memory, 0);
                self.operation = Operation::Scalars {
                    entries: [
                        (dold, Some(old)),
                        (a, Some(value)),
                        (Span::new(0, Int(Width::W1), 0), None),
                    ],
                    len: 2,
                };
                next_pc
            }
            (JOIN, [Addr(dest), Addr(cid)]) => {
                let dest = Span::scalar(self.address(*dest)?, Width::W1);
                let cid = Span::scalar(self.address(*cid)?, Width::W27);
                self.check(dest, AccessKind::Write)?;
                self.check(cid, AccessKind::Read)?;
                let next_pc = self.next_pc()?;
                let target_cid = cid.read(&mut MemoryAccess::Exclusive(self.memory), 0);
                let state = usize::try_from(target_cid)
                    .ok()
                    .filter(|&target| target != index)
                    .and_then(|target| controllers.get(target))
                    .ok_or_else(|| self.fault(FaultKind::IllegalOperand, None))?
                    .exec_state();
                if state == ExecState::Running {
                    return Ok(Control::BlockJoin(PendingJoin {
                        target_cid,
                        dest_addr: dest.start,
                        next_pc,
                    }));
                }
                self.scalar_write(dest, state.to_trit().into());
                next_pc
            }
            (CID | GETFP, [Addr(dest)]) => {
                let dest = Span::scalar(self.address(*dest)?, Width::W27);
                self.check(dest, AccessKind::Write)?;
                let next_pc = self.next_pc()?;
                self.scalar_write(
                    dest,
                    if instruction.opcode == GETFP {
                        self.fp
                    } else {
                        controllers[index].id()
                    },
                );
                next_pc
            }
            _ => self.data(instruction)?,
        };
        Ok(Control::Continue(next))
    }

    fn spawn(
        &mut self,
        destination: AddrDesc,
        target: TargetDesc,
        frame: AddrDesc,
        next_cid: i64,
    ) -> Result<Control, Fault> {
        let target = self.target(target)?;
        let fp = self.address(frame)?;
        let next_pc = self.next_pc()?;
        let destination = Span::scalar(self.address(destination)?, Width::W27);
        self.check(destination, AccessKind::Write)?;
        if next_cid > H {
            return Err(self.fault(FaultKind::IllegalOperand, None));
        }
        self.scalar_write(destination, next_cid);
        Ok(Control::Spawn {
            target,
            fp,
            next_pc,
        })
    }

    fn scalar_write(&mut self, span: Span, value: i64) {
        let empty = Span::new(0, Int(Width::W1), 0);
        self.operation = Operation::Scalars {
            entries: [(span, Some(value)), (empty, None), (empty, None)],
            len: 1,
        };
    }

    fn fault(&self, kind: FaultKind, detail: Option<FaultDetail>) -> Fault {
        Fault {
            kind,
            pc: self.pc,
            detail,
        }
    }

    fn checked_address(&self, address: i128) -> Result<i64, Fault> {
        let limit = i128::from(H);
        if (-limit..=limit).contains(&address) {
            Ok(address as i64)
        } else {
            Err(self.fault(
                FaultKind::AddressOverflow,
                Some(FaultDetail::Address(address)),
            ))
        }
    }

    fn relative(&self, offset: i128) -> Result<i64, Fault> {
        self.checked_address(i128::from(self.pc) + offset)
    }

    fn fp_relative(&self, offset: i64) -> Result<i64, Fault> {
        self.checked_address(i128::from(self.fp) + i128::from(offset))
    }

    fn next_pc(&self) -> Result<i64, Fault> {
        self.relative(self.len as i128)
    }

    fn read_word(&mut self, address: i64) -> Result<i64, Fault> {
        let word = Span::scalar(address, Width::W27);
        self.check(word, AccessKind::Read)?;
        Ok(word.read(&mut MemoryAccess::Exclusive(self.memory), 0))
    }

    fn address(&mut self, desc: AddrDesc) -> Result<i64, Fault> {
        use AddrDesc::*;
        match desc {
            FpRelative27(offset) => self.fp_relative(offset),
            FpRelative9(offset) => self.fp_relative(offset.into()),
            IndirectFpRelative27(offset) => self.read_word(self.fp_relative(offset)?),
            IndirectFpRelative9(offset) => self.read_word(self.fp_relative(offset.into())?),
            Absolute27(value) => Ok(value),
            Absolute9(value) => Ok(value.into()),
            PcRelative27(offset) => self.relative(offset.into()),
            PcRelative9(offset) => self.relative(offset.into()),
            IndirectAbsolute27(ptr) => self.read_word(ptr),
            IndirectAbsolute9(ptr) => self.read_word(ptr.into()),
            IndirectPcRelative27(offset) => self.read_word(self.relative(offset.into())?),
            IndirectPcRelative9(offset) => self.read_word(self.relative(offset.into())?),
        }
    }

    fn quantity(&mut self, desc: QtyDesc) -> Result<i64, Fault> {
        match desc {
            QtyDesc::Imm9(value) => Ok(value.into()),
            QtyDesc::Imm27(value) => Ok(value),
            QtyDesc::Indirect(address) => {
                let address = self.address(address)?;
                self.read_word(address)
            }
        }
    }

    fn target(&mut self, target: TargetDesc) -> Result<i64, Fault> {
        match target {
            TargetDesc::Addr(addr) => self.address(addr),
            TargetDesc::Next => self.next_pc(),
        }
    }

    fn track_read(&mut self, start: i64, len: i64) {
        if let Some(banks) = &mut self.read_banks {
            banks.push(Memory::bank_range(start, len));
        }
    }

    fn check(&mut self, span: Span, access: AccessKind) -> Result<(), Fault> {
        self.memory
            .check_range(span.start.into(), span.len.into(), access)
            .map_err(|error| Fault::from_memory(self.pc, error))?;
        if access == AccessKind::Read {
            self.track_read(span.start, span.len);
        }
        Ok(())
    }

    fn branch_direction(&mut self, conditions: &[Operand], width: Width) -> Result<Trit, Fault> {
        let (a, b) = match conditions {
            [Operand::Addr(a)] => (self.address(*a)?, None),
            [Operand::Addr(a), Operand::Addr(b)] => (self.address(*a)?, Some(self.address(*b)?)),
            _ => unreachable!("invalid decoded branch conditions"),
        };
        let a = Span::new(a, Int(width), 1);
        self.check(a, AccessKind::Read)?;
        if let Some(b) = b {
            let b = Span::new(b, Int(width), 1);
            self.check(b, AccessKind::Read)?;
            let mut memory = MemoryAccess::Exclusive(self.memory);
            Ok(compare(a.read(&mut memory, 0), b.read(&mut memory, 0)))
        } else {
            Ok(core::sign_trit(
                a.read(&mut MemoryAccess::Exclusive(self.memory), 0),
            ))
        }
    }

    fn data(&mut self, instruction: &DecodedInstruction) -> Result<i64, Fault> {
        use Opcode::*;

        let opcode = instruction.opcode;
        let mode = instruction.mode;
        let mut addresses = [0; 5];
        let mut quantities = [0; 2];
        let mut address_slots = addresses.iter_mut();
        let mut quantity_count = 0;
        let mut immediate = 0;
        for &operand in instruction.operands() {
            match operand {
                Operand::Addr(desc) => *address_slots.next().unwrap() = self.address(desc)?,
                Operand::Quantity(desc) => {
                    quantities[quantity_count] = self.quantity(desc)?;
                    quantity_count += 1;
                }
                Operand::Immediate(value) => immediate = value,
                Operand::Target(_) => unreachable!("target in a decoded data instruction"),
            }
        }

        let illegal = self.fault(FaultKind::IllegalOperand, None);
        let (count, shift) = match quantities[..quantity_count] {
            [count] => (count, 0),
            [shift, count] => {
                if !(0..=H).contains(&shift) {
                    return Err(illegal);
                }
                (count, shift as u64)
            }
            _ => unreachable!("invalid decoded quantity fields"),
        };
        if !(1..=H).contains(&count) {
            return Err(illegal);
        }

        let (output_count, extents) = access_layout(opcode);
        let mut spans = [Span::new(0, Int(Width::W1), 0); 5];
        for (index, (&start, extent)) in addresses.iter().zip(extents).enumerate() {
            let span = match extent {
                Extent::Vector => Span::new(start, mode, count),
                Extent::Integer(width) => Span::new(start, Int(*width), count),
                Extent::Scalar => Span::new(start, mode, 1),
                Extent::Table => Span::new(start, Int(Width::W27), 1),
                Extent::ConvertedFloat => {
                    let destination = match mode {
                        Float(Float27) => Float54,
                        Float(Float54) => Float27,
                        Int(_) => unreachable!("integer mode for FCVT"),
                    };
                    Span::new(start, Float(destination), count)
                }
            };
            let access = if index < output_count {
                AccessKind::Write
            } else {
                AccessKind::Read
            };
            self.check(span, access)?;
            spans[index] = span;
        }
        let (outputs, inputs) = spans[..extents.len()].split_at(output_count);
        let vector_inputs = if opcode == LUT3 { &inputs[1..] } else { inputs };
        if let [a, b] = outputs {
            if a.overlaps(*b) {
                return Err(illegal);
            }
        }
        if !matches!(opcode, COPY | SUM | DOT | TDOT) {
            for output in outputs {
                for input in vector_inputs {
                    if output.overlaps(*input) && !output.same_range(*input) {
                        return Err(illegal);
                    }
                }
            }
        }

        let mut memory = MemoryAccess::Exclusive(self.memory);
        let arithmetic_fault = match opcode {
            DIV | REM | DIVR => (0..count)
                .find(|&i| inputs[1].read(&mut memory, i) == 0)
                .map(|i| (FaultKind::DivisionByZero, i)),
            FTOI => (0..count)
                .find(|&i| btf::ftoi(inputs[0].read_float(&mut memory, i)).is_err())
                .map(|i| (FaultKind::InvalidFloatConversion, i)),
            _ => None,
        };
        if let Some((kind, i)) = arithmetic_fault {
            return Err(self.fault(kind, Some(FaultDetail::ElementIndex(i))));
        }
        let next = self.next_pc()?;

        self.operation = Operation::Data(DataPlan {
            opcode,
            mode,
            spans,
            span_count: extents.len(),
            output_count,
            count,
            immediate,
            shift,
        });
        Ok(next)
    }
}

impl DataPlan {
    fn is_reduction(&self) -> bool {
        matches!(self.opcode, Opcode::SUM | Opcode::DOT | Opcode::TDOT)
    }

    fn shard_limit(&self) -> i64 {
        if self.opcode == Opcode::COPY && self.spans[0].overlaps(self.spans[1]) {
            return 0;
        }
        if matches!(self.mode, Float(_)) {
            self.count / 128
        } else {
            self.spans[..self.span_count]
                .iter()
                .map(|s| s.len)
                .max()
                .unwrap()
                / BANK_SIZE
        }
    }

    // Rebase only vector operands. The LUT and reduction destination are scalars.
    fn slice(&self, indices: Range<i64>) -> Self {
        let mut shard = *self;
        shard.count = indices.end - indices.start;
        for (i, span) in shard.spans[..self.span_count].iter_mut().enumerate() {
            if (i == 0 && self.is_reduction()) || (i == 1 && self.opcode == Opcode::LUT3) {
                continue;
            }
            span.start = span.element(indices.start);
            span.len = shard.count * span.element_trits;
        }
        shard
    }

    fn snapshot_table(&self, memory: &mut MemoryAccess<'_>) -> Option<[Trit; 27]> {
        (self.opcode == Opcode::LUT3).then(|| memory.read_array(self.spans[1].start))
    }

    fn partial_sum(&self, memory: &mut MemoryAccess<'_>) -> i64 {
        reduce(
            memory,
            self.spans[0],
            &self.spans[1..self.span_count],
            self.count,
        )
    }

    fn commit(&self, memory: &mut MemoryAccess<'_>) {
        if self.is_reduction() {
            let sum = self.partial_sum(memory);
            self.spans[0].write(memory, 0, sum);
        } else {
            let table = self.snapshot_table(memory);
            self.commit_elements(memory, table.as_ref());
        }
    }

    fn commit_elements(&self, memory: &mut MemoryAccess<'_>, table: Option<&[Trit; 27]>) {
        use Opcode::*;

        let (outputs, inputs) = self.spans[..self.span_count].split_at(self.output_count);
        let Self {
            opcode,
            mode,
            count,
            immediate,
            shift,
            ..
        } = *self;
        // All architectural faults have been checked. Only unchecked memory accesses follow.
        match (opcode, mode) {
            (COPY | NOT | AND | OR | XOR, _) | (FILL, Int(Width::W1)) => {
                packed_vector(memory, opcode, outputs[0], inputs, immediate)
            }
            (FILL, _) => fill(memory, outputs[0], immediate),
            (LUT3, _) => apply_lut(memory, outputs[0], inputs, table.unwrap()),
            (ADD | SUB | MUL, Int(width)) => {
                apply_integer_batch(memory, opcode, width, outputs[0], inputs, count)
            }
            (FADD | FSUB | FMUL | FDIV | FNEG | FABS | FSQRT, Float(format)) => {
                apply_float_batch(memory, opcode, format, outputs[0], inputs, count)
            }
            (_, Float(format)) => {
                for i in 0..count {
                    apply_float(memory, opcode, format, outputs, inputs, i);
                }
            }
            _ => {
                for i in 0..count {
                    apply_element(memory, opcode, outputs, inputs, i, shift);
                }
            }
        }
    }
}

/// Access extents in encoded address order, with outputs first for each data opcode.
enum Extent {
    Vector,
    Integer(Width),
    Scalar,
    Table,
    ConvertedFloat,
}

fn access_layout(opcode: Opcode) -> (usize, &'static [Extent]) {
    use Extent::*;
    use Opcode::*;
    const TRITS: Extent = Integer(Width::W1);
    match opcode {
        FILL => (1, &[Vector]),
        COPY | NOT => (1, &[TRITS, TRITS]),
        ADD | SUB | MUL | DIV | REM | FADD | FSUB | FMUL | FDIV => (1, &[Vector, Vector, Vector]),
        NEG | ABS | SHL | SHR | ROL | ROR | REV | FNEG | FABS | FSQRT => (1, &[Vector, Vector]),
        SIGN => (1, &[TRITS, Vector]),
        ADDO | SUBO => (2, &[Vector, TRITS, Vector, Vector]),
        ADDC | SUBC => (2, &[Vector, TRITS, Vector, Vector, TRITS]),
        MULW | DIVR => (2, &[Vector, Vector, Vector, Vector]),
        AND | OR | XOR => (1, &[TRITS, TRITS, TRITS]),
        LUT3 => (1, &[TRITS, Table, TRITS, TRITS, TRITS]),
        CMP | EQ => (1, &[TRITS, Vector, Vector]),
        SEL3 => (1, &[Vector, TRITS, Vector, Vector, Vector]),
        SUM => (1, &[Scalar, Vector]),
        DOT => (1, &[Scalar, Vector, Vector]),
        TDOT => (1, &[Scalar, Vector, TRITS]),
        FCMP => (2, &[TRITS, TRITS, Vector, Vector]),
        FCLASS => (1, &[Integer(Width::W3), Vector]),
        ITOF => (1, &[Vector, Integer(Width::W27)]),
        FTOI => (1, &[Integer(Width::W27), Vector]),
        FCVT => (1, &[ConvertedFloat, Vector]),
        JMP | JAL | BR3 | BRS | BRCMP | NOP | HALT | TRAP | SYSCALL | CAS | XCHG | SPAWN | JOIN
        | GETFP | SETFP | CID | YIELD => {
            unreachable!("control instruction has no data access layout")
        }
    }
}

#[derive(Clone, Copy)]
struct Span {
    start: i64,
    len: i64,
    element_trits: i64,
    mode: InstructionMode,
}

impl Span {
    fn scalar(start: i64, width: Width) -> Self {
        Self::new(start, Int(width), 1)
    }

    fn new(start: i64, mode: InstructionMode, count: i64) -> Self {
        let element_trits = match mode {
            Int(width) => i64::from(width.trits()),
            Float(format) => format.total() as i64,
        };
        // count <= H and element_trits <= 54, so the full length fits i64.
        Self {
            start,
            len: element_trits * count,
            element_trits,
            mode,
        }
    }

    fn end(self) -> i64 {
        self.start + self.len
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end() && other.start < self.end()
    }

    fn same_range(self, other: Self) -> bool {
        self.start == other.start && self.end() == other.end()
    }

    fn element(self, index: i64) -> i64 {
        self.start + index * self.element_trits
    }

    fn read(self, memory: &mut MemoryAccess<'_>, index: i64) -> i64 {
        memory.read_int(self.element(index), self.mode.int_width())
    }

    fn write(self, memory: &mut MemoryAccess<'_>, index: i64, value: i64) {
        let address = self.element(index);
        let width = self.mode.int_width();
        if width == Width::W1 {
            memory.write_trit(address, value as Trit);
        } else {
            memory.write_int(address, width, value);
        }
    }

    fn float_format(self) -> FloatFormat {
        match self.mode {
            Float(format) => format,
            Int(_) => unreachable!("float access to an integer span"),
        }
    }

    fn read_float(self, memory: &mut MemoryAccess<'_>, index: i64) -> DecodedFloat {
        let address = self.element(index);
        match self.float_format() {
            Float27 => btf::decode27(&memory.read_array(address)),
            Float54 => btf::decode54(&memory.read_array(address)),
        }
    }

    fn write_float(self, memory: &mut MemoryAccess<'_>, index: i64, value: DecodedFloat) {
        let address = self.element(index);
        match self.float_format() {
            Float27 => memory.write_trits(address, &btf::encode27(value)),
            Float54 => memory.write_trits(address, &btf::encode54(value)),
        }
    }
}

fn compare(a: i64, b: i64) -> Trit {
    a.cmp(&b) as Trit
}

type LogicTable = [[u8; 243]; 243];

fn logic_table(opcode: Opcode) -> &'static LogicTable {
    static AND: OnceLock<Box<LogicTable>> = OnceLock::new();
    static OR: OnceLock<Box<LogicTable>> = OnceLock::new();
    static XOR: OnceLock<Box<LogicTable>> = OnceLock::new();
    let (slot, op): (_, fn(Trit, Trit) -> Trit) = match opcode {
        Opcode::AND => (&AND, core::trit_and),
        Opcode::OR => (&OR, core::trit_or),
        Opcode::XOR => (&XOR, core::trit_xor),
        _ => unreachable!(),
    };
    slot.get_or_init(|| {
        let mut table: Box<LogicTable> = vec![[0; 243]; 243].into_boxed_slice().try_into().unwrap();
        table[0][0] = (op(-1, -1) + 1) as u8 * 121;
        for a in 0..243 {
            for b in 0..243 {
                let digit = op((a % 3) as Trit - 1, (b % 3) as Trit - 1) + 1;
                // The upper four digits are the previously computed smaller pair.
                table[a][b] = digit as u8 + 3 * (table[a / 3][b / 3] % 81);
            }
        }
        table
    })
}

fn scalar_logic(op: Opcode, a: Trit, b: Trit) -> Trit {
    match op {
        Opcode::NOT => core::trit_not(a),
        Opcode::AND => core::trit_and(a, b),
        Opcode::OR => core::trit_or(a, b),
        Opcode::XOR => core::trit_xor(a, b),
        _ => unreachable!(),
    }
}

// Split at every operand's Bank boundary, then at the common 5T alignment.
// A bounded raw-byte snapshot avoids holding any two Bank locks together.
fn packed_vector(
    memory: &mut MemoryAccess<'_>,
    op: Opcode,
    dst: Span,
    inputs: &[Span],
    value: i64,
) {
    if op == Opcode::COPY && dst.len <= 81 {
        let len = dst.len as usize;
        let mut buf = [0 as Trit; 81];
        memory.read_into(inputs[0].start, &mut buf[..len]);
        memory.write_trits(dst.start, &buf[..len]);
        return;
    }
    let backwards = op == Opcode::COPY && dst.start > inputs[0].start && dst.overlaps(inputs[0]);
    let mut remaining = dst.len;
    while remaining > 0 {
        let cursor = if backwards {
            remaining - 1
        } else {
            dst.len - remaining
        };
        let offset = |span: Span| Memory::bank_location(span.start + cursor).1 as i64;
        let phase = offset(dst) % 5;
        let mut aligned = true;
        let mut len = remaining;
        for span in std::iter::once(&dst).chain(inputs) {
            let local = offset(*span);
            aligned &= local % 5 == phase;
            len = len.min(if backwards {
                local + 1
            } else {
                BANK_SIZE - local
            });
        }
        let edge = if backwards {
            (phase + 1) % 5
        } else {
            (5 - phase) % 5
        };
        let packed = aligned && edge == 0 && len >= 5;
        len = if packed {
            (len / 5).min(TRIT_CHUNK as i64) * 5
        } else if aligned && edge != 0 {
            len.min(edge)
        } else {
            len.min(TRIT_CHUNK as i64)
        };
        let pos = if backwards { remaining - len } else { cursor };
        let address = dst.start + pos;
        if packed {
            packed_chunk(
                memory,
                op,
                address,
                inputs,
                pos,
                len as usize / 5,
                value as Trit,
            );
        } else {
            scalar_chunk(
                memory,
                op,
                address,
                inputs,
                pos,
                len as usize,
                value as Trit,
            );
        }
        remaining -= len;
    }
}

fn packed_chunk(
    memory: &mut MemoryAccess<'_>,
    op: Opcode,
    address: i64,
    inputs: &[Span],
    pos: i64,
    n: usize,
    value: Trit,
) {
    let mut bytes = [0; TRIT_CHUNK];
    let bytes = &mut bytes[..n];
    let constant = match op {
        Opcode::FILL => Some((value + 1) as u8 * 121),
        Opcode::COPY if !memory.has_bank(inputs[0].start + pos) => Some(core::ZERO_PACKED_BYTE),
        _ => None,
    };
    if constant.is_none() {
        memory.read_blocks(inputs[0].start + pos, bytes);
        match op {
            Opcode::NOT => bytes.iter_mut().for_each(|x| *x = 242 - *x),
            Opcode::COPY => (),
            _ => {
                let mut rhs = [0; TRIT_CHUNK];
                memory.read_blocks(inputs[1].start + pos, &mut rhs[..n]);
                let table = logic_table(op);
                for (x, &y) in bytes.iter_mut().zip(&rhs) {
                    *x = table[*x as usize][y as usize];
                }
            }
        }
    }
    let zero = constant.map_or_else(
        || bytes.iter().all(|&x| x == core::ZERO_PACKED_BYTE),
        |x| x == core::ZERO_PACKED_BYTE,
    );
    let write = |out: &mut [u8]| match constant {
        Some(byte) => out.fill(byte),
        None => out.copy_from_slice(bytes),
    };
    match memory {
        MemoryAccess::Exclusive(m) => m.write_blocks(address, n, zero, write),
        MemoryAccess::Shared(m) => m.write_blocks_shared(address, n, zero, write),
    }
}

fn scalar_chunk(
    memory: &mut MemoryAccess<'_>,
    op: Opcode,
    address: i64,
    inputs: &[Span],
    pos: i64,
    n: usize,
    value: Trit,
) {
    let mut a = [0; TRIT_CHUNK];
    let out = &mut a[..n];
    if op == Opcode::FILL {
        out.fill(value);
    } else {
        memory.read_into(inputs[0].start + pos, out);
        if op != Opcode::COPY {
            let mut b = [0; TRIT_CHUNK];
            if let Some(src) = inputs.get(1) {
                memory.read_into(src.start + pos, &mut b[..n]);
            }
            for (x, &y) in out.iter_mut().zip(&b) {
                *x = scalar_logic(op, *x, y);
            }
        }
    }
    memory.write_trits(address, out);
}

fn fill(memory: &mut MemoryAccess<'_>, destination: Span, value: i64) {
    if destination.len == destination.element_trits {
        destination.write(memory, 0, value);
        return;
    }
    let mut buffer = [0; 540];
    let width = destination.element_trits as usize;
    let (element, remaining) = buffer.split_at_mut(width);
    core::encode_int_unchecked(value, element);
    for slot in remaining.chunks_exact_mut(width) {
        slot.copy_from_slice(element);
    }
    for offset in (0..destination.len).step_by(buffer.len()) {
        let len = (destination.len - offset).min(buffer.len() as i64) as usize;
        memory.write_trits(destination.start + offset, &buffer[..len]);
    }
}

fn reduce(memory: &mut MemoryAccess<'_>, destination: Span, inputs: &[Span], count: i64) -> i64 {
    let mut a = [0; ELEMENT_CHUNK * 27];
    let mut b = [0; ELEMENT_CHUNK * 27];
    let width = destination.element_trits as usize;
    let mut acc = 0;
    if let Some(rhs) = inputs.get(1) {
        if rhs.element_trits == 1 {
            for i in (0..count).step_by(ELEMENT_CHUNK) {
                let elements = (count - i).min(ELEMENT_CHUNK as i64) as usize;
                let lhs = &mut a[..elements * width];
                let weights = &mut b[..elements];
                memory.read_into(inputs[0].element(i), lhs);
                memory.read_into(rhs.element(i), weights);
                let mut partial: i64 = 0;
                for (slot, &w) in lhs.chunks_exact(width).zip(weights.iter()) {
                    if w == 1 {
                        partial += core::decode_int_unchecked(slot);
                    } else if w == -1 {
                        partial -= core::decode_int_unchecked(slot);
                    }
                }
                acc = core::reduce_balanced(i128::from(acc) + i128::from(partial), width as u32);
            }
            return acc;
        }
    }
    for i in (0..count).step_by(ELEMENT_CHUNK) {
        let elements = (count - i).min(ELEMENT_CHUNK as i64) as usize;
        let lhs = &mut a[..elements * width];
        memory.read_into(inputs[0].element(i), lhs);
        let values = lhs.chunks_exact(width).map(core::decode_int_unchecked);
        let partial: i128 = if let Some(rhs) = inputs.get(1) {
            let rhs_width = rhs.element_trits as usize;
            let weights = &mut b[..elements * rhs_width];
            memory.read_into(rhs.element(i), weights);
            values
                .zip(
                    weights
                        .chunks_exact(rhs_width)
                        .map(core::decode_int_unchecked),
                )
                .map(|(a, b)| i128::from(a) * i128::from(b))
                .sum()
        } else {
            values.map(i128::from).sum()
        };
        // Even 64 maximal Word products fit in i128. Reduction can wait until the chunk ends.
        acc = core::reduce_balanced(i128::from(acc) + partial, width as u32);
    }
    acc
}

fn apply_lut(
    memory: &mut MemoryAccess<'_>,
    destination: Span,
    inputs: &[Span],
    table: &[Trit; 27],
) {
    let inputs = &inputs[1..];
    let mut a = [0; TRIT_CHUNK];
    let mut b = [0; TRIT_CHUNK];
    let mut c = [0; TRIT_CHUNK];
    for offset in (0..destination.len).step_by(TRIT_CHUNK) {
        let len = (destination.len - offset).min(TRIT_CHUNK as i64) as usize;
        let output = &mut a[..len];
        memory.read_into(inputs[0].start + offset, output);
        memory.read_into(inputs[1].start + offset, &mut b[..len]);
        memory.read_into(inputs[2].start + offset, &mut c[..len]);
        for (i, value) in output.iter_mut().enumerate() {
            *value = core::lut3(table, *value, b[i], c[i]);
        }
        memory.write_trits(destination.start + offset, output);
    }
}

fn apply_integer_batch(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    width: Width,
    destination: Span,
    inputs: &[Span],
    count: i64,
) {
    let wt = width.trits();
    if count == 1 {
        let a = inputs[0].read(memory, 0);
        let b = inputs[1].read(memory, 0);
        let result = match opcode {
            Opcode::ADD => core::add_mod(a, b, wt),
            Opcode::SUB => core::sub_mod(a, b, wt),
            Opcode::MUL => core::mul_mod(a, b, wt),
            _ => unreachable!("opcode has no batched integer arithmetic"),
        };
        destination.write(memory, 0, result);
        return;
    }
    let mut a = [0; ELEMENT_CHUNK * 27];
    let mut b = [0; ELEMENT_CHUNK * 27];
    let w = width.trits() as usize;
    for i in (0..count).step_by(ELEMENT_CHUNK) {
        let len = (count - i).min(ELEMENT_CHUNK as i64) as usize * w;
        let (output, rhs) = (&mut a[..len], &mut b[..len]);
        memory.read_into(inputs[0].element(i), output);
        memory.read_into(inputs[1].element(i), rhs);
        match opcode {
            Opcode::ADD => {
                for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs);
                    core::encode_int_unchecked(core::add_mod(a, b, wt), slot);
                }
            }
            Opcode::SUB => {
                for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs);
                    core::encode_int_unchecked(core::sub_mod(a, b, wt), slot);
                }
            }
            Opcode::MUL => {
                for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
                    let a = core::decode_int_unchecked(slot);
                    let b = core::decode_int_unchecked(rhs);
                    core::encode_int_unchecked(core::mul_mod(a, b, wt), slot);
                }
            }
            _ => unreachable!("opcode has no batched integer arithmetic"),
        }
        memory.write_trits(destination.element(i), output);
    }
}

fn apply_element(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    outputs: &[Span],
    inputs: &[Span],
    i: i64,
    shift: u64,
) {
    use Opcode::*;

    let mut read = |index: usize| inputs[index].read(memory, i);
    let w = outputs[0].mode.int_width().trits();
    let value = match opcode {
        DIV => read(0) / read(1),
        REM => read(0) % read(1),
        NEG => core::neg_val(read(0)),
        ABS => core::abs_val(read(0)),
        SIGN => core::sign_trit(read(0)).into(),
        ADDO | SUBO | ADDC | SUBC => {
            let a = read(0);
            let b = read(1);
            let (low, carry) = match opcode {
                ADDO => core::add_overflow(a, b, w),
                SUBO => core::sub_overflow(a, b, w),
                ADDC => core::add_with_carry(a, b, read(2) as Trit, w),
                SUBC => core::sub_with_carry(a, b, read(2) as Trit, w),
                _ => unreachable!(),
            };
            outputs[1].write(memory, i, carry.into());
            low
        }
        MULW | DIVR => {
            let a = read(0);
            let b = read(1);
            let (first, second) = if opcode == MULW {
                core::mul_wide(a, b, w)
            } else {
                (a / b, a % b)
            };
            outputs[1].write(memory, i, second);
            first
        }
        SHL => core::shl(read(0), w, shift),
        SHR => core::shr(read(0), w, shift),
        ROL => core::rol(read(0), w, shift),
        ROR => core::ror(read(0), w, shift),
        REV => core::rev_trits(read(0), w),
        CMP => compare(read(0), read(1)).into(),
        EQ => {
            if read(0) == read(1) {
                1
            } else {
                -1
            }
        }
        SEL3 => {
            let selected = (2 + read(0)) as usize;
            read(selected)
        }
        _ => unreachable!("opcode has no element-wise execution"),
    };
    outputs[0].write(memory, i, value);
}

fn apply_float_batch(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    format: FloatFormat,
    destination: Span,
    inputs: &[Span],
    count: i64,
) {
    use Opcode::*;

    if count == 1 {
        let a = inputs[0].read_float(memory, 0);
        let value = match opcode {
            FADD => btf::fadd(a, inputs[1].read_float(memory, 0), format),
            FSUB => btf::fsub(a, inputs[1].read_float(memory, 0), format),
            FMUL => btf::fmul(a, inputs[1].read_float(memory, 0), format),
            FDIV => btf::fdiv(a, inputs[1].read_float(memory, 0), format),
            FNEG => btf::fneg(a),
            FABS => btf::fabs(a),
            FSQRT => btf::fsqrt(a, format),
            _ => unreachable!("opcode has no batched floating-point arithmetic"),
        };
        destination.write_float(memory, 0, value);
        return;
    }

    let mut a = [0; ELEMENT_CHUNK * 54];
    let mut b = [0; ELEMENT_CHUNK * 54];
    let w = format.total();
    for i in (0..count).step_by(ELEMENT_CHUNK) {
        let len = (count - i).min(ELEMENT_CHUNK as i64) as usize * w;
        let (output, rhs) = (&mut a[..len], &mut b[..len]);
        memory.read_into(inputs[0].element(i), output);
        if let Some(input) = inputs.get(1) {
            memory.read_into(input.element(i), rhs);
        }
        for (slot, rhs) in output.chunks_exact_mut(w).zip(rhs.chunks_exact(w)) {
            let a = format.decode(slot);
            let value = match opcode {
                FADD => btf::fadd(a, format.decode(rhs), format),
                FSUB => btf::fsub(a, format.decode(rhs), format),
                FMUL => btf::fmul(a, format.decode(rhs), format),
                FDIV => btf::fdiv(a, format.decode(rhs), format),
                FNEG => btf::fneg(a),
                FABS => btf::fabs(a),
                FSQRT => btf::fsqrt(a, format),
                _ => unreachable!("opcode has no batched floating-point arithmetic"),
            };
            format.encode_into(value, slot);
        }
        memory.write_trits(destination.element(i), output);
    }
}

fn apply_float(
    memory: &mut MemoryAccess<'_>,
    opcode: Opcode,
    format: FloatFormat,
    outputs: &[Span],
    inputs: &[Span],
    i: i64,
) {
    use Opcode::*;

    let output = outputs[0];
    if opcode == ITOF {
        let value = btf::itof(inputs[0].read(memory, i), format);
        output.write_float(memory, i, value);
        return;
    }

    let a = inputs[0].read_float(memory, i);
    let result = match opcode {
        FCVT => btf::fcvt(a, format, output.float_format()),
        FCMP => {
            let (rel, ord) = btf::fcmp(a, inputs[1].read_float(memory, i));
            output.write(memory, i, rel.into());
            outputs[1].write(memory, i, ord.into());
            return;
        }
        FCLASS => {
            output.write(memory, i, btf::fclass(a).into());
            return;
        }
        FTOI => {
            let value = btf::ftoi(a).expect("FTOI prevalidated before any writes");
            output.write(memory, i, value);
            return;
        }
        _ => unreachable!("opcode has no floating-point execution"),
    };
    output.write_float(memory, i, result);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{decode_balanced_i64, encode_balanced_i64, BANK_SIZE};
    use crate::isa::{encode_instruction, Instruction};
    use crate::memory::{MemoryRegion, Permissions};
    use crate::vm::{ExecState, Vm};
    use Opcode::*;

    // A full CID space cannot be allocated in a test. Exercise the same planner
    // with its next ID at the boundary, including a simultaneously invalid Dcid.
    #[test]
    fn spawn_cid_exhaustion_is_checked_last() {
        use AddrDesc::Absolute9;
        let mut memory = Memory::new();
        memory
            .add_region(MemoryRegion {
                start: 0,
                len: 27,
                perms: RW,
            })
            .unwrap();
        let mut planner = Planner {
            memory: &mut memory,
            pc: 0,
            fp: 0,
            len: 42,
            read_banks: None,
            operation: Operation::None,
        };
        let target = TargetDesc::Addr(Absolute9(100));
        for (dest, kind) in [
            (30, FaultKind::UnmappedMemory),
            (0, FaultKind::IllegalOperand),
        ] {
            assert!(
                matches!(planner.spawn(Absolute9(dest), target, Absolute9(200), H+1), Err(fault) if fault.kind == kind)
            );
            assert!(matches!(planner.operation, Operation::None));
        }
        assert!(planner
            .spawn(Absolute9(0), target, Absolute9(200), H)
            .is_ok());
    }

    const WIDTHS: [Width; 4] = [Width::W1, Width::W3, Width::W9, Width::W27];
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        exec: false,
    };
    const PC: i64 = -1000;
    const BANK_EDGE: i64 = BANK_SIZE / 2 + 1;
    const D: i64 = -1;
    const EXTRA: i64 = 100;
    const A: i64 = BANK_EDGE - 1;
    const B: i64 = BANK_EDGE + 100;
    const C: i64 = BANK_EDGE + 200;
    const P: i64 = BANK_EDGE + 300;

    fn map(memory: &mut Memory, start: i64, len: i64, perms: Permissions) {
        memory
            .add_region(MemoryRegion { start, len, perms })
            .unwrap();
    }

    fn memory() -> Memory {
        let mut memory = Memory::new();
        for (start, len) in [(-96, 96), (0, 196), (BANK_EDGE - 64, 64), (BANK_EDGE, 480)] {
            map(&mut memory, start, len, RW);
        }
        memory
    }

    fn addr(address: i64) -> Operand {
        Operand::Addr(AddrDesc::Absolute27(address))
    }

    fn qty(value: i16) -> Operand {
        Operand::Quantity(QtyDesc::Imm9(value))
    }

    fn step(mut memory: Memory, opcode: Opcode, width: Width, operands: Vec<Operand>) -> Vm {
        let code = encode_instruction(&Instruction {
            opcode,
            mode: Int(width),
            operands,
        });
        memory
            .load_region(
                MemoryRegion {
                    start: PC,
                    len: code.len() as i64,
                    perms: Permissions {
                        exec: true,
                        ..Permissions::default()
                    },
                },
                &code,
            )
            .unwrap();
        let mut vm = Vm::new(memory, PC);
        if vm.step() == ExecState::Running {
            assert_eq!(vm.pc(), PC + code.len() as i64);
            assert_eq!(vm.fault(), None);
        }
        vm
    }

    fn vector(memory: Memory, opcode: Opcode, width: Width, addresses: &[i64], n: usize) -> Vm {
        let mut operands: Vec<_> = addresses.iter().copied().map(addr).collect();
        operands.push(qty(n as i16));
        step(memory, opcode, width, operands)
    }

    fn set(memory: &mut Memory, start: i64, width: Width, values: &[i64]) {
        for (i, &value) in values.iter().enumerate() {
            memory
                .write_int(
                    i128::from(start) + i as i128 * i128::from(width.trits()),
                    width,
                    value,
                )
                .unwrap();
        }
    }

    fn output(vm: &Vm, start: i64, width: Width, expected: &[i64]) {
        assert_eq!(vm.exec_state(), ExecState::Running, "{:?}", vm.fault());
        for (i, &value) in expected.iter().enumerate() {
            let address = start + i as i64 * i64::from(width.trits());
            assert_eq!(
                vm.memory().read_int(address.into(), width).unwrap(),
                value,
                "element {i} at {address}"
            );
        }
    }

    fn fault(vm: &Vm, kind: FaultKind, detail: Option<FaultDetail>) {
        assert_eq!(vm.exec_state(), ExecState::Faulted);
        assert_eq!(vm.pc(), PC);
        assert_eq!(
            vm.fault(),
            Some(&Fault {
                kind,
                pc: PC,
                detail
            })
        );
    }

    fn wrap(value: i128, half: i64) -> i64 {
        let half = i128::from(half);
        ((value + half).rem_euclid(2 * half + 1) - half) as i64
    }

    fn commit_vector(memory: &mut Memory, instruction: &str, shared: bool) {
        let source = format!(".entry {PC}\n.segment code, {PC}, x\n{instruction}");
        let bytes = tasm::assemble_to_bytes(&source).unwrap();
        let program = crate::tef::TefProgram::from_bytes(&bytes).unwrap();
        let code = &program.segments[0];
        memory
            .load_region(
                MemoryRegion {
                    start: code.address,
                    len: code.memory_size,
                    perms: code.perms,
                },
                &code.data,
            )
            .unwrap();
        let vm = Vm::new(Memory::new(), PC);
        let mut cache = DecodeCache::new();
        let plan = plan(memory, &mut cache, vm.controllers(), 0, shared).unwrap();
        if shared {
            plan.commit(MemoryAccess::Shared(memory));
        } else {
            plan.commit(MemoryAccess::Exclusive(memory));
        }
    }

    #[test]
    fn packed_logic_tables_match_all_five_individual_digits() {
        for op in [AND, OR, XOR] {
            let table = logic_table(op);
            for (a, row) in table.iter().enumerate() {
                let lhs = core::unpack_5trits(a as u8).unwrap();
                for (b, &result) in row.iter().enumerate() {
                    let rhs = core::unpack_5trits(b as u8).unwrap();
                    assert_eq!(
                        core::unpack_5trits(result).unwrap(),
                        std::array::from_fn(|i| scalar_logic(op, lhs[i], rhs[i]))
                    );
                }
            }
        }
    }

    #[test]
    fn packed_operations_switch_phase_when_one_operand_crosses_a_bank() {
        let n = 405;
        let dst = BANK_EDGE - 103;
        let lhs = dst - BANK_SIZE - 25;
        for shared in [false, true] {
            for delta in [0, 1] {
                let src = lhs + delta;
                for op in [COPY, NOT, AND, OR, XOR, FILL] {
                    let mut memory = Memory::new();
                    let a: Vec<Trit> = (0..n).map(|i| ((i / 5 + i / 7) % 3) as Trit - 1).collect();
                    let b: Vec<Trit> = (0..n).map(|i| ((i / 9 + i) % 3) as Trit - 1).collect();
                    map(&mut memory, dst - 1, n as i64 + 2, RW);
                    map(&mut memory, src, n as i64, RW);
                    memory.write_trits_unchecked(src, &a);
                    memory.write_trits_unchecked(dst, &b);
                    memory.write_trit_unchecked(dst - 1, 1);
                    memory.write_trit_unchecked(dst + n as i64, -1);
                    let asm = match op {
                        COPY | NOT => format!("{op:?} [{dst}], [{src}], {n}"),
                        FILL => format!("FILL.1 [{dst}], 1, {n}"),
                        _ => format!("{op:?} [{dst}], [{src}], [{dst}], {n}"),
                    };
                    commit_vector(&mut memory, &asm, shared);
                    let mut expected = vec![1];
                    expected.extend((0..n).map(|i| match op {
                        COPY => a[i],
                        FILL => 1,
                        _ => scalar_logic(op, a[i], b[i]),
                    }));
                    expected.push(-1);
                    assert_eq!(memory.read_trits_unchecked(dst - 1, n + 2), expected);
                }
            }
        }
    }

    #[test]
    fn batched_copy_preserves_overlaps_across_unaligned_chunks() {
        const COUNT: usize = 3 * TRIT_CHUNK + 37;
        const GAP: usize = 41;
        let initial: [Trit; COUNT + GAP + 2] =
            std::array::from_fn(|i| ((i * i / 17 + i / 7) % 3) as Trit - 1);
        for shared in [false, true] {
            for base in [-73, BANK_EDGE - 119] {
                for (dst, src) in [(1, GAP + 1), (GAP + 1, 1)] {
                    let mut memory = Memory::new();
                    map(&mut memory, base, initial.len() as i64, RW);
                    memory.write_trits(base.into(), &initial).unwrap();
                    commit_vector(
                        &mut memory,
                        &format!(
                            "COPY [{}], [{}], {COUNT}",
                            base + dst as i64,
                            base + src as i64
                        ),
                        shared,
                    );
                    let mut expected = initial;
                    expected.copy_within(src..src + COUNT, dst);
                    assert_eq!(
                        memory.read_trits(base.into(), initial.len()).unwrap(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn batched_fill_tiles_elements_and_leaves_guard_trits() {
        let start = BANK_EDGE - 13;
        for shared in [false, true] {
            for width in WIDTHS {
                let w = width.trits() as usize;
                let count = 1080 / w + 3;
                let value = -width.half_bound() / 2 - 1;
                let mut expected = vec![1];
                expected.extend(encode_balanced_i64(value, w).unwrap().repeat(count));
                expected.push(-1);
                let mut memory = Memory::new();
                map(&mut memory, start - 1, expected.len() as i64, RW);
                memory.write_trit((start - 1).into(), 1).unwrap();
                memory
                    .write_trit((start + (count * w) as i64).into(), -1)
                    .unwrap();
                commit_vector(
                    &mut memory,
                    &format!("FILL.{w} [{start}], {value}, {count}"),
                    shared,
                );
                assert_eq!(
                    memory
                        .read_trits((start - 1).into(), expected.len())
                        .unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn batched_logic_keeps_aliases_and_the_original_lut_table() {
        const COUNT: usize = 2 * TRIT_CHUNK + 13;
        let a: [Trit; COUNT] = std::array::from_fn(|i| (i / 9 % 3) as Trit - 1);
        let b: [Trit; COUNT] = std::array::from_fn(|i| (i / 3 % 3) as Trit - 1);
        let c: [Trit; COUNT] = std::array::from_fn(|i| (i % 3) as Trit - 1);
        let table: [Trit; 27] = std::array::from_fn(|i| ((i + 1) % 3) as Trit - 1);
        let start = BANK_EDGE - 87;
        for shared in [false, true] {
            for (instruction, output, operation) in [
                (format!("NOT [{start}], [{start}], {COUNT}"), start, NOT),
                (
                    format!("AND [-20000], [{start}], [-20000], {COUNT}"),
                    -20000,
                    AND,
                ),
                (
                    format!("OR [{start}], [{start}], [-20000], {COUNT}"),
                    start,
                    OR,
                ),
                (
                    format!("XOR [-20000], [{start}], [-20000], {COUNT}"),
                    -20000,
                    XOR,
                ),
                (
                    format!(
                        "LUT3 [{start}], [{}], [{start}], [-20000], [-40000], {COUNT}",
                        start - 11
                    ),
                    start,
                    LUT3,
                ),
            ] {
                let mut memory = Memory::new();
                map(&mut memory, start - 11, COUNT as i64 + 11, RW);
                for (address, data) in [(start, &a), (-20000, &b), (-40000, &c)] {
                    if address != start {
                        map(&mut memory, address, COUNT as i64, RW);
                    }
                    memory.write_trits(address.into(), data).unwrap();
                }
                let mut lhs = a;
                if operation == LUT3 {
                    memory.write_trits((start - 11).into(), &table).unwrap();
                    lhs[..16].copy_from_slice(&table[11..]);
                }
                let expected: [Trit; COUNT] = std::array::from_fn(|i| match operation {
                    NOT => core::trit_not(lhs[i]),
                    AND => core::trit_and(lhs[i], b[i]),
                    OR => core::trit_or(lhs[i], b[i]),
                    XOR => core::trit_xor(lhs[i], b[i]),
                    LUT3 => core::lut3(&table, lhs[i], b[i], c[i]),
                    _ => unreachable!(),
                });
                commit_vector(&mut memory, &instruction, shared);
                assert_eq!(memory.read_trits(output.into(), COUNT).unwrap(), expected);
            }
        }
    }

    #[test]
    fn batched_reductions_read_all_inputs_before_overlapping_write() {
        const COUNT: usize = 2 * ELEMENT_CHUNK + 5;
        let a: [i64; COUNT] = std::array::from_fn(|i| H - i as i64);
        let b: [i64; COUNT] = std::array::from_fn(|i| (i % 3) as i64 - 1);
        let start = BANK_EDGE - 153;
        let dest = start + 27 * (COUNT as i64 - 2) + 4;
        for shared in [false, true] {
            for (opcode, width, scale, rhs) in [
                ("SUM", Width::W1, 1, ""),
                ("DOT", Width::W27, H, ", [2000]"),
                ("TDOT", Width::W1, 1, ", [2000]"),
            ] {
                let mut memory = Memory::new();
                map(&mut memory, start, COUNT as i64 * 27, RW);
                set(&mut memory, start, Width::W27, &a);
                let mut expected = memory.read_trits(start.into(), COUNT * 27).unwrap();
                if !rhs.is_empty() {
                    map(
                        &mut memory,
                        2000,
                        COUNT as i64 * i64::from(width.trits()),
                        RW,
                    );
                    set(&mut memory, 2000, width, &b.map(|value| value * scale));
                }
                let sum = a
                    .iter()
                    .zip(b)
                    .map(|(&a, b)| {
                        i128::from(a) * i128::from(if rhs.is_empty() { 1 } else { b * scale })
                    })
                    .sum();
                let offset = (dest - start) as usize;
                expected[offset..offset + 27]
                    .copy_from_slice(&encode_balanced_i64(wrap(sum, H), 27).unwrap());
                commit_vector(
                    &mut memory,
                    &format!("{opcode}.27 [{dest}], [{start}]{rhs}, {COUNT}"),
                    shared,
                );
                assert_eq!(
                    memory.read_trits(start.into(), COUNT * 27).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn fill_and_integer_arithmetic_at_every_width() {
        for width in WIDTHS {
            let h = width.half_bound();
            let a = [-h, 0, h];
            let b = [2.min(h), -1, h];
            for n in [1, 3] {
                let vm = step(
                    memory(),
                    FILL,
                    width,
                    vec![addr(D), Operand::Immediate(-h), qty(n as i16)],
                );
                output(&vm, D, width, &[-h; 3][..n]);
                assert_eq!(
                    vm.memory()
                        .read_int(i128::from(D) + n as i128 * i128::from(width.trits()), width),
                    Ok(0)
                );

                for opcode in [ADD, SUB, MUL, DIV, REM, NEG, ABS, SIGN] {
                    let mut memory = memory();
                    set(&mut memory, A, width, &a);
                    set(&mut memory, B, width, &b);
                    let addresses = if matches!(opcode, NEG | ABS | SIGN) {
                        &[D, A][..]
                    } else {
                        &[D, A, B][..]
                    };
                    let vm = vector(memory, opcode, width, addresses, n);
                    let expected: Vec<_> = (0..n)
                        .map(|i| {
                            let (a, b) = (i128::from(a[i]), i128::from(b[i]));
                            match opcode {
                                ADD => wrap(a + b, h),
                                SUB => wrap(a - b, h),
                                MUL => wrap(a * b, h),
                                DIV => (a / b) as i64,
                                REM => (a - b * (a / b)) as i64,
                                NEG => -a as i64,
                                ABS => a.abs() as i64,
                                SIGN => a.signum() as i64,
                                _ => unreachable!(),
                            }
                        })
                        .collect();
                    output(
                        &vm,
                        D,
                        if opcode == SIGN { Width::W1 } else { width },
                        &expected,
                    );
                }
            }
        }
    }

    #[test]
    fn extended_results_at_every_width() {
        for width in WIDTHS {
            let h = width.half_bound();
            let a = [h, -h, h];
            let b = [h, 2.min(h), -1];
            let carry = [1, -1, 1];
            for n in [1, 3] {
                for opcode in [ADDO, SUBO, ADDC, SUBC, MULW, DIVR] {
                    let mut memory = memory();
                    set(&mut memory, A, width, &a);
                    set(&mut memory, B, width, &b);
                    set(&mut memory, C, Width::W1, &carry);
                    let addresses = if matches!(opcode, ADDC | SUBC) {
                        &[D, EXTRA, A, B, C][..]
                    } else {
                        &[D, EXTRA, A, B][..]
                    };
                    let vm = vector(memory, opcode, width, addresses, n);
                    let (first, second): (Vec<_>, Vec<_>) = (0..n)
                        .map(|i| {
                            let (a, b, c) =
                                (i128::from(a[i]), i128::from(b[i]), i128::from(carry[i]));
                            let x = match opcode {
                                ADDO => a + b,
                                SUBO => a - b,
                                ADDC => a + b + c,
                                SUBC => a - b + c,
                                MULW => a * b,
                                DIVR => return ((a / b) as i64, (a - b * (a / b)) as i64),
                                _ => unreachable!(),
                            };
                            let low = wrap(x, h);
                            (
                                low,
                                ((x - i128::from(low)) / (2 * i128::from(h) + 1)) as i64,
                            )
                        })
                        .unzip();
                    let high_width = if matches!(opcode, MULW | DIVR) {
                        width
                    } else {
                        Width::W1
                    };
                    output(&vm, D, width, &first);
                    output(&vm, EXTRA, high_width, &second);
                }
            }
        }
    }

    #[test]
    fn explicit_carries_chain_across_words_and_banks() {
        let width = Width::W27;
        for (low_op, high_op, sign) in [(ADDO, ADDC, 1), (SUBO, SUBC, -1)] {
            let mut memory = memory();
            set(&mut memory, A, width, &[sign * H; 3]);
            set(&mut memory, B, width, &[1, 0, 0]);
            let output = |i| D + i * i64::from(width.trits());
            let source = |base, i| base + i * i64::from(width.trits());
            let mut program = Vec::new();
            for i in 0..3 {
                let mut operands = vec![
                    addr(output(i)),
                    addr(EXTRA + i),
                    addr(source(A, i)),
                    addr(source(B, i)),
                ];
                let opcode = if i == 0 {
                    low_op
                } else {
                    operands.push(addr(EXTRA + i - 1));
                    high_op
                };
                operands.push(qty(1));
                program.extend(encode_instruction(&Instruction {
                    opcode,
                    mode: Int(width),
                    operands,
                }));
            }
            program.extend(encode_instruction(&Instruction {
                opcode: HALT,
                mode: Int(width),
                operands: vec![],
            }));
            memory
                .load_region(
                    MemoryRegion {
                        start: PC,
                        len: program.len() as i64,
                        perms: Permissions {
                            exec: true,
                            ..Permissions::default()
                        },
                    },
                    &program,
                )
                .unwrap();
            let mut vm = Vm::new(memory, PC);
            assert_eq!(vm.run(), ExecState::Halted);
            for i in 0..3 {
                assert_eq!(vm.memory().read_int(output(i).into(), width), Ok(-sign * H));
                assert_eq!(vm.memory().read_trit((EXTRA + i).into()), Ok(sign as Trit));
            }
        }
    }

    #[test]
    fn logic_tables_and_lut_snapshot_with_destination_inside_table() {
        let a = [-1, -1, -1, 0, 0, 0, 1, 1, 1];
        let b = [-1, 0, 1, -1, 0, 1, -1, 0, 1];
        for (opcode, expected) in [
            (NOT, [1, 1, 1, 0, 0, 0, -1, -1, -1]),
            (AND, [-1, -1, -1, -1, 0, 0, -1, 0, 1]),
            (OR, [-1, 0, 1, 0, 0, 1, 1, 1, 1]),
            (XOR, [1, -1, 0, -1, 0, 1, 0, 1, -1]),
        ] {
            for n in [1, 9] {
                let mut memory = memory();
                set(&mut memory, A, Width::W1, &a);
                set(&mut memory, B, Width::W1, &b);
                let addresses = if opcode == NOT {
                    &[D, A][..]
                } else {
                    &[D, A, B][..]
                };
                let vm = vector(memory, opcode, Width::W27, addresses, n);
                output(&vm, D, Width::W1, &expected[..n]);
            }
        }

        let mut table: [i64; 27] = std::array::from_fn(|i| ((i * i + i / 3) % 3) as i64 - 1);
        table[1] = 1;
        let mut indices = vec![0, 1];
        indices.extend(0..27);
        let a: Vec<_> = indices.iter().map(|i| i / 9 - 1).collect();
        let b: Vec<_> = indices.iter().map(|i| i / 3 % 3 - 1).collect();
        let c: Vec<_> = indices.iter().map(|i| i % 3 - 1).collect();
        let expected: Vec<_> = indices.iter().map(|&i| table[i as usize]).collect();
        for n in [1, indices.len()] {
            let mut memory = memory();
            set(&mut memory, A, Width::W1, &table);
            set(&mut memory, B, Width::W1, &a);
            set(&mut memory, C, Width::W1, &b);
            set(&mut memory, P, Width::W1, &c);
            let vm = vector(memory, LUT3, Width::W27, &[A + 1, A, B, C, P], n);
            output(&vm, A + 1, Width::W1, &expected[..n]);
        }
    }

    #[test]
    fn shifts_and_reversal_follow_low_trit_first_order() {
        for width in WIDTHS {
            let w = width.trits() as usize;
            let digits: Vec<Trit> = (0..w).map(|i| [1, -1, 0, -1][i % 4]).collect();
            let original = decode_balanced_i64(&digits).unwrap();
            for opcode in [SHL, SHR, ROL, ROR, REV] {
                let shifts = [0, 1, w as i64, w as i64 + 1, H];
                let tested_shifts = if opcode == REV {
                    &shifts[..1]
                } else {
                    &shifts[..]
                };
                let trit_at = |i| {
                    usize::try_from(i)
                        .ok()
                        .and_then(|i| digits.get(i))
                        .copied()
                        .unwrap_or(0)
                };
                for &k in tested_shifts {
                    let expected: Vec<_> = (0..w)
                        .map(|i| match opcode {
                            SHL => trit_at(i as i64 - k),
                            SHR => trit_at(i as i64 + k),
                            ROL => digits[(i + w - (k % w as i64) as usize) % w],
                            ROR => digits[(i + (k % w as i64) as usize) % w],
                            REV => digits[w - i - 1],
                            _ => unreachable!(),
                        })
                        .collect();
                    let value = decode_balanced_i64(&expected).unwrap();
                    for n in [1, 2] {
                        let mut memory = memory();
                        set(&mut memory, A, width, &[original, -original]);
                        let mut operands = vec![addr(D), addr(A)];
                        if opcode != REV {
                            operands.push(Operand::Quantity(QtyDesc::Imm27(k)));
                        }
                        operands.push(qty(n as i16));
                        let vm = step(memory, opcode, width, operands);
                        output(&vm, D, width, &[value, -value][..n]);
                    }
                }
            }
        }
    }

    #[test]
    fn compare_equality_and_selection_use_their_mixed_widths() {
        for width in WIDTHS {
            let h = width.half_bound();
            for n in [1, 3] {
                for (opcode, expected) in [(CMP, [-1, 0, 1]), (EQ, [-1, 1, -1])] {
                    let mut memory = memory();
                    set(&mut memory, A, width, &[-h, h, h]);
                    set(&mut memory, B, width, &[h, h, -h]);
                    let vm = vector(memory, opcode, width, &[D, A, B], n);
                    output(&vm, D, Width::W1, &expected[..n]);
                }
                let mut memory = memory();
                set(&mut memory, EXTRA, Width::W1, &[-1, 0, 1]);
                set(&mut memory, A, width, &[-h, h, 0]);
                set(&mut memory, B, width, &[0, -h, h]);
                set(&mut memory, C, width, &[h, 0, h]);
                let vm = vector(memory, SEL3, width, &[D, EXTRA, A, B, C], n);
                output(&vm, D, width, &[-h, -h, h][..n]);
            }
        }
    }

    #[test]
    fn copy_uses_trit_counts_and_memmove_in_both_directions() {
        for base in [-2, BANK_EDGE - 2] {
            for (dst, src, count) in [(0, 1, 5), (1, 0, 5), (0, 0, 5), (5, 4, 1)] {
                let initial = [-1, 1, 0, -1, 1, 0];
                let mut expected = initial;
                expected.copy_within(src..src + count, dst);
                let mut memory = memory();
                set(&mut memory, base, Width::W1, &initial);
                let vm = vector(
                    memory,
                    COPY,
                    Width::W27,
                    &[base + dst as i64, base + src as i64],
                    count,
                );
                output(&vm, base, Width::W1, &expected);
            }
        }
    }

    #[test]
    fn reductions_write_one_word_after_reading_an_overlapping_vector() {
        for width in WIDTHS {
            let h = width.half_bound();
            let a = [h, h, h];
            for (opcode, b_width, b) in [
                (SUM, width, [1, 1, 1]),
                (DOT, width, [h, h, -h]),
                (TDOT, Width::W1, [1, 0, -1]),
            ] {
                for n in [1, 3] {
                    let mut memory = memory();
                    set(&mut memory, A, width, &a);
                    set(&mut memory, B, b_width, &b);
                    let destination = A + 1;
                    let addresses = if opcode == SUM {
                        &[destination, A][..]
                    } else {
                        &[destination, A, B][..]
                    };
                    let sum = (0..n).map(|i| i128::from(a[i]) * i128::from(b[i])).sum();
                    let vm = vector(memory, opcode, width, addresses, n);
                    output(&vm, destination, width, &[wrap(sum, h)]);
                    let end = i128::from(destination) + i128::from(width.trits());
                    assert_eq!(
                        vm.memory().read_trit(end),
                        Ok(1),
                        "only one output word is written"
                    );
                }
            }
        }
    }

    #[test]
    fn division_scans_for_the_first_zero_and_leaves_both_outputs_intact() {
        for width in WIDTHS {
            let h = width.half_bound();
            for opcode in [DIV, REM, DIVR] {
                let mut memory = memory();
                set(&mut memory, D, width, &[h, -h, h]);
                set(&mut memory, EXTRA, width, &[-h, h, -h]);
                set(&mut memory, A, width, &[-h, h, 0]);
                set(&mut memory, B, width, &[1, 0, 0]);
                let addresses = if opcode == DIVR {
                    &[D, EXTRA, A, B][..]
                } else {
                    &[D, A, B][..]
                };
                let vm = vector(memory, opcode, width, addresses, 3);
                fault(
                    &vm,
                    FaultKind::DivisionByZero,
                    Some(FaultDetail::ElementIndex(1)),
                );
                for (start, values) in [(D, [h, -h, h]), (EXTRA, [-h, h, -h])] {
                    let expected: Vec<_> = values
                        .into_iter()
                        .flat_map(|v| encode_balanced_i64(v, width.trits() as usize).unwrap())
                        .collect();
                    assert_eq!(
                        vm.inspect_memory(start.into(), expected.len()),
                        Ok(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn partial_aliases_fault_and_exact_aliases_use_old_element_values() {
        let width = Width::W27;
        for (opcode, addresses) in [
            (SIGN, &[A, A][..]),
            (CMP, &[A, A, B]),
            (EQ, &[A, A, B]),
            (ADDO, &[D, A, A, B]),
            (SUBC, &[D, A, A, B, C]),
            (SEL3, &[D, D, A, B, C]),
            (MULW, &[D, D + 1, A, B]),
            (DIVR, &[D, D, A, B]),
        ] {
            let mut memory = memory();
            set(&mut memory, D, width, &[1]);
            set(&mut memory, A, width, &[H]);
            let vm = vector(memory, opcode, width, addresses, 1);
            fault(&vm, FaultKind::IllegalOperand, None);
            assert_eq!(vm.memory().read_int(D.into(), width), Ok(1));
            assert_eq!(vm.memory().read_int(A.into(), width), Ok(H));
        }

        for (opcode, addresses, expected) in [
            (ADD, &[A, A, B][..], [-H, H]),
            (ADDC, &[A, C, A, B, C], [-H + 1, H - 1]),
        ] {
            let mut memory = memory();
            set(&mut memory, A, width, &[H, -H]);
            set(&mut memory, B, width, &[1, -1]);
            set(&mut memory, C, Width::W1, &[1, -1]);
            let vm = vector(memory, opcode, width, addresses, 2);
            output(&vm, A, width, &expected);
            if opcode == ADDC {
                output(&vm, C, Width::W1, &[1, -1]);
            }
        }

        let mut data = memory();
        set(&mut data, A, width, &[H, -H]);
        set(&mut data, B, width, &[-H, -H]);
        let square = i128::from(H) * i128::from(H);
        let low = wrap(square, H);
        let high = ((square - i128::from(low)) / (2 * i128::from(H) + 1)) as i64;
        let vm = vector(data, MULW, width, &[A, B, A, B], 2);
        output(&vm, A, width, &[-low, low]);
        output(&vm, B, width, &[-high, high]);

        let mut memory = memory();
        set(&mut memory, A, width, &[H]);
        set(&mut memory, B, width, &[1]);
        let vm = vector(memory, ADDO, width, &[D, D + 27, A, B], 1);
        output(&vm, D, width, &[-H]);
        output(&vm, D + 27, Width::W1, &[1]);
    }

    #[test]
    fn sel3_checks_unselected_candidates_in_operand_order() {
        let mut memory = memory();
        let blocked = 800;
        map(&mut memory, blocked, 27, Permissions::default());
        set(&mut memory, D, Width::W27, &[-H]);
        set(&mut memory, EXTRA, Width::W1, &[-1]);
        set(&mut memory, A, Width::W27, &[H]);
        let vm = vector(memory, SEL3, Width::W27, &[D, EXTRA, A, blocked, H], 1);
        fault(
            &vm,
            FaultKind::AccessViolation,
            Some(FaultDetail::Address(blocked.into())),
        );
        assert_eq!(vm.memory().read_int(D.into(), Width::W27), Ok(-H));

        let vm = vector(self::memory(), SEL3, Width::W27, &[D, EXTRA, A, B, H], 1);
        fault(
            &vm,
            FaultKind::AddressOverflow,
            Some(FaultDetail::Address(i128::from(H) + 1)),
        );
    }

    #[test]
    fn exact_alias_requires_both_permissions_and_inputs_may_overlap() {
        let mut data = memory();
        let write_only = -500;
        map(&mut data, write_only, 3, Permissions { read: false, ..RW });
        let vm = vector(data, NEG, Width::W3, &[write_only, write_only], 1);
        fault(
            &vm,
            FaultKind::AccessViolation,
            Some(FaultDetail::Address(write_only.into())),
        );
        assert_eq!(vm.inspect_memory(write_only.into(), 3), Ok(vec![0; 3]));

        let mut data = memory();
        data.write_trits(A.into(), &[-1, 0, 0, 1]).unwrap();
        let vm = vector(data, ADD, Width::W3, &[D, A, A + 1], 1);
        output(&vm, D, Width::W3, &[8]);
    }
}
