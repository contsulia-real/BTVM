//! Address generation, range validation, and memory-to-memory execution.

use std::ops::{Range, RangeInclusive};
use std::sync::{Arc, Mutex};

use crate::backend::VectorBackend;
use crate::btf::{self, DecodedFloat, FloatFormat, FloatFormat::*};
use crate::core::{self, BANK_SIZE, Trit, Width};
use crate::isa::{InstructionMode, InstructionMode::*, Opcode};
use crate::memory::Memory;
use crate::vm::PendingJoin;
use crate::worker_pool::{Task, WorkerPool};

mod block;
mod cache;
mod exec;
mod planner;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_concurrency;

#[cfg(feature = "jit")]
pub(crate) use block::FastOp;
pub(crate) use block::{BlockCache, FastAddr, FastOpKind};
pub(crate) use cache::DecodeCache;
use exec::{
    apply_element, apply_float, apply_float_batch, apply_float_conv_batch, apply_integer_batch,
    apply_lut, compare, fill, packed_vector, reduce,
};
pub(crate) use planner::{next_is_gpu_resident, plan};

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
const INT_ELEMENT_CHUNK: usize = 256;
const FLOAT_ELEMENT_CHUNK: usize = 128;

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

    pub(crate) fn is_gpu_resident_candidate(&self) -> bool {
        matches!(
            &self.operation,
            Operation::Data(data) if data.is_gpu_resident_candidate()
        )
    }

    pub(crate) fn writes_memory(&self) -> bool {
        match &self.operation {
            Operation::None => false,
            Operation::Scalars { entries, len } => {
                entries[..*len as usize].iter().any(|(_, v)| v.is_some())
            }
            Operation::Data(data) => data.output_count > 0,
        }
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

    pub(crate) fn commit_sharded(
        &self,
        memory: &mut Arc<Memory>,
        pool: &mut WorkerPool,
        backend: &Arc<dyn VectorBackend>,
    ) -> bool {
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
            let backend = Arc::clone(backend);
            let partials = partials.clone();
            tasks.push(Box::new(move || {
                let mut access = MemoryAccess::Shared(&memory);
                if let Some(partials) = partials {
                    let sum = shard.partial_sum(&mut access, &*backend);
                    partials.lock().unwrap().push(sum);
                } else {
                    shard.commit_elements(&mut access, &*backend, table.as_ref());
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

    pub(crate) fn push_batch_tasks(
        batch: &Arc<Vec<(usize, Self)>>,
        idx: usize,
        budget: i64,
        memory: &Arc<Memory>,
        backend: &Arc<dyn VectorBackend>,
        tasks: &mut Vec<Task>,
    ) {
        if budget >= 2
            && let Operation::Data(data) = &batch[idx].1.operation
            && !data.is_reduction()
            && data.opcode != Opcode::LUT3
        {
            let lanes = data.shard_limit().min(budget);
            if lanes >= 2 {
                for lane in 0..lanes {
                    let shard =
                        data.slice(lane * data.count / lanes..(lane + 1) * data.count / lanes);
                    let memory = Arc::clone(memory);
                    let backend = Arc::clone(backend);
                    tasks.push(Box::new(move || {
                        shard.commit_elements(&mut MemoryAccess::Shared(&memory), &*backend, None);
                    }) as Task);
                }
                return;
            }
        }
        let batch = Arc::clone(batch);
        let memory = Arc::clone(memory);
        let backend = Arc::clone(backend);
        tasks.push(Box::new(move || {
            batch[idx]
                .1
                .commit(MemoryAccess::Shared(&memory), &*backend)
        }) as Task);
    }

    pub(crate) fn commit(&self, mut memory: MemoryAccess<'_>, backend: &dyn VectorBackend) {
        match &self.operation {
            Operation::None => {}
            Operation::Scalars { entries, len } => {
                if let MemoryAccess::Exclusive(mem) = &memory
                    && backend.has_any_device_state()
                {
                    backend.invalidate_device_cache(mem);
                }
                for &(span, value) in &entries[..*len as usize] {
                    if let Some(value) = value {
                        span.write(&mut memory, 0, value);
                    }
                }
            }
            Operation::Data(data) => data.commit(&mut memory, backend),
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
            Self::Exclusive(memory) => memory.write_int_valid_unchecked(start, width, value),
            Self::Shared(memory) => memory.write_int_valid_shared_unchecked(start, width, value),
        }
    }

    fn write_trits(&mut self, start: i64, trits: &[Trit]) {
        match self {
            Self::Exclusive(memory) => memory.write_trits_valid_unchecked(start, trits),
            Self::Shared(memory) => memory.write_trits_valid_shared_unchecked(start, trits),
        }
    }

    fn read_w27_batch(&mut self, start: i64, dst: &mut [i64]) {
        match self {
            Self::Exclusive(memory) => memory.read_w27_batch_exclusive(start, dst),
            Self::Shared(memory) => memory.read_w27_batch(start, dst),
        }
    }

    fn write_w27_batch(&mut self, start: i64, src: &[i64]) {
        match self {
            Self::Exclusive(memory) => memory.write_w27_batch(start, src),
            Self::Shared(memory) => memory.write_w27_batch_shared(start, src),
        }
    }
}

impl DataPlan {
    fn is_reduction(&self) -> bool {
        matches!(self.opcode, Opcode::SUM | Opcode::DOT | Opcode::TDOT)
    }

    fn is_gpu_resident_candidate(&self) -> bool {
        self.mode == Int(Width::W27)
            && self.count > 1
            && (self.is_reduction()
                || matches!(self.opcode, Opcode::ADD | Opcode::SUB | Opcode::MUL))
    }

    fn shard_limit(&self) -> i64 {
        if self.opcode == Opcode::COPY && self.spans[0].overlaps(self.spans[1]) {
            return 0;
        }
        let max_len = self.spans[..self.span_count]
            .iter()
            .map(|s| s.len)
            .max()
            .unwrap();
        match (self.opcode, self.mode) {
            (_, Float(_)) => self.count / 256,
            (Opcode::LUT3, _) => {
                if max_len < 2 * BANK_SIZE {
                    0
                } else {
                    (max_len / (2 * BANK_SIZE)).max(2)
                }
            }
            (Opcode::COPY | Opcode::NOT | Opcode::AND | Opcode::OR | Opcode::XOR, _)
            | (Opcode::FILL, Int(Width::W1)) => {
                if max_len < 2 * BANK_SIZE {
                    0
                } else {
                    (max_len / (6 * BANK_SIZE)).max(2)
                }
            }
            _ => {
                if max_len < 2 * BANK_SIZE {
                    0
                } else {
                    (max_len / (4 * BANK_SIZE)).max(2)
                }
            }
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

    fn partial_sum(&self, memory: &mut MemoryAccess<'_>, backend: &dyn VectorBackend) -> i64 {
        reduce(
            memory,
            backend,
            self.spans[0],
            &self.spans[1..self.span_count],
            self.count,
        )
    }

    fn commit(&self, memory: &mut MemoryAccess<'_>, backend: &dyn VectorBackend) {
        if let MemoryAccess::Exclusive(mem) = memory
            && self.mode == Int(Width::W27)
            && self.count > 1
        {
            if matches!(self.opcode, Opcode::ADD | Opcode::SUB | Opcode::MUL)
                && backend.try_resident_w27_binop(
                    self.opcode,
                    mem,
                    self.spans[0].start,
                    self.spans[1].start,
                    self.spans[2].start,
                    self.count as usize,
                )
            {
                return;
            }
            if self.is_reduction() {
                let rhs = (self.span_count > 2)
                    .then(|| (self.spans[2].start, self.spans[2].element_trits));
                if rhs.is_none_or(|(_, w)| w == 1 || w == 27)
                    && let Some(total) = backend.try_resident_w27_reduce(
                        self.opcode,
                        mem,
                        self.spans[1].start,
                        rhs,
                        self.count as usize,
                    )
                {
                    let sum = core::reduce_balanced(total, 27);
                    backend.flush_device_overlapping(mem, self.spans[0].start, self.spans[0].len);
                    self.spans[0].write(memory, 0, sum);
                    return;
                }
            }
        }
        if let MemoryAccess::Exclusive(mem) = memory
            && backend.has_any_device_state()
        {
            backend.invalidate_device_cache(mem);
        }
        if self.is_reduction() {
            let sum = self.partial_sum(memory, backend);
            self.spans[0].write(memory, 0, sum);
        } else {
            let table = self.snapshot_table(memory);
            self.commit_elements(memory, backend, table.as_ref());
        }
    }

    fn commit_elements(
        &self,
        memory: &mut MemoryAccess<'_>,
        backend: &dyn VectorBackend,
        table: Option<&[Trit; 27]>,
    ) {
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
                packed_vector(memory, backend, opcode, outputs[0], inputs, immediate)
            }
            (FILL, _) => fill(memory, outputs[0], immediate),
            (LUT3, _) => apply_lut(memory, backend, outputs[0], inputs, table.unwrap()),
            (ADD | SUB | MUL, Int(width)) => {
                apply_integer_batch(memory, backend, opcode, width, outputs[0], inputs, count)
            }
            (FADD | FSUB | FMUL | FDIV | FNEG | FABS | FSQRT, Float(format)) => {
                apply_float_batch(memory, backend, opcode, format, outputs[0], inputs, count)
            }
            (ITOF | FTOI | FCVT, Float(format)) if count > 1 => {
                apply_float_conv_batch(memory, opcode, format, outputs[0], inputs[0], count)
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
            Float27 => btf::decode27_unchecked(&memory.read_array(address)),
            Float54 => btf::decode54_unchecked(&memory.read_array(address)),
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
