use crate::btf::{self, FloatFormat::*};
use crate::core::{self, H, Trit, Width};
use crate::isa::{
    AddrDesc, DecodeError, DecodedInstruction, InstructionMode::*, Opcode, Operand, QtyDesc,
    TargetDesc, decode_instruction_into,
};
use crate::memory::{AccessKind, Memory};
use crate::vm::{Controller, ExecState, Fault, FaultDetail, FaultKind, PendingJoin};

use super::{
    BankRanges, Control, DataPlan, DecodeCache, Extent, MemoryAccess, Operation, Plan, Span,
    access_layout, compare,
};

pub(crate) fn next_is_gpu_resident(memory: &mut Memory, cache: &mut DecodeCache, pc: i64) -> bool {
    if memory.has_writable_exec() {
        return false;
    }
    let epoch = memory.code_epoch();
    let instruction = if let Some(&cached) = cache.get(pc, epoch) {
        cached
    } else {
        let mut cursor = i128::from(pc);
        let Ok(decoded) = decode_instruction_into(&mut |buf| {
            memory.check_range(cursor, buf.len() as i128, AccessKind::Exec)?;
            memory.read_trits_into_exclusive_unchecked(cursor as i64, buf);
            cursor += buf.len() as i128;
            Ok::<(), crate::memory::MemoryError>(())
        }) else {
            return false;
        };
        cache.insert(pc, epoch, decoded);
        decoded
    };
    if instruction.opcode == Opcode::HALT {
        return true;
    }
    if instruction.mode != Int(Width::W27)
        || !matches!(
            instruction.opcode,
            Opcode::ADD | Opcode::SUB | Opcode::MUL | Opcode::SUM | Opcode::DOT | Opcode::TDOT
        )
    {
        return false;
    }
    instruction.operands().iter().all(|&op| match op {
        Operand::Addr(desc) => !matches!(
            desc,
            AddrDesc::IndirectFpRelative27(_)
                | AddrDesc::IndirectFpRelative9(_)
                | AddrDesc::IndirectAbsolute27(_)
                | AddrDesc::IndirectAbsolute9(_)
                | AddrDesc::IndirectPcRelative27(_)
                | AddrDesc::IndirectPcRelative9(_)
        ),
        Operand::Quantity(QtyDesc::Imm9(v)) => v > 1,
        Operand::Quantity(QtyDesc::Imm27(v)) => v > 1,
        Operand::Quantity(QtyDesc::Indirect(_)) => false,
        Operand::Immediate(_) | Operand::Target(_) => false,
    })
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

pub(super) struct Planner<'a> {
    pub(super) fp: i64,
    pub(super) memory: &'a mut Memory,
    pub(super) pc: i64,
    pub(super) len: usize,
    pub(super) read_banks: Option<BankRanges<16>>,
    pub(super) operation: Operation,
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

    pub(super) fn spawn(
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
            .check_range_i64(span.start, span.len, access)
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
        if let [a, b] = outputs
            && a.overlaps(*b)
        {
            return Err(illegal);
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
