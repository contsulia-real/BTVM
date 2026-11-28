//! Instruction metadata and field-by-field Tritcode encoding.

use std::fmt;

use crate::btf::FloatFormat;
use crate::core::{decode_int_unchecked, encode_balanced_i64, validate_trit, Trit, Width};

pub const MIN_INSTRUCTION_TRITS: usize = 6;
pub const MAX_INSTRUCTION_TRITS: usize = 193;
pub(crate) const MAX_OPERANDS: usize = 6;
pub(crate) const FLOAT_OPCODE_ID: u8 = 78;
pub(crate) const CONCURRENCY_OPCODE_ID: u8 = 79;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpcodeGroup {
    Data,
    Arithmetic,
    ExtendedPrecision,
    Logic,
    Shift,
    Relation,
    Reduction,
    ControlFlow,
    System,
    Float,
    Concurrency,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperandKind {
    Addr,
    Target { allow_next: bool },
    Quantity,
    ModeImmediate,
    WordImmediate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpcodeSpec {
    pub opcode: Opcode,
    pub mnemonic: &'static str,
    pub id: u8,
    pub group: OpcodeGroup,
    /// Whether this opcode uses the integer width suffix.
    pub has_width: bool,
    pub subop: Option<u8>,
    pub operands: &'static [OperandKind],
}

macro_rules! define_opcodes {
    (
        $($name:ident = $id:literal, $group:ident, $width:literal, [$($operand:expr),*];)*
        $(@$extension_group:ident = $extension_id:ident {
            $($extension:ident = $subop:literal, [$($extension_operand:expr),*];)*
        })*
    ) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub enum Opcode {
            $($name,)*
            $($($extension,)*)*
        }

        pub static OPCODE_SPECS: [OpcodeSpec; 61] = [
            $(OpcodeSpec {
                opcode: Opcode::$name,
                mnemonic: stringify!($name),
                id: $id,
                group: OpcodeGroup::$group,
                has_width: $width,
                subop: None,
                operands: &[$($operand),*],
            },)*
            $($(OpcodeSpec {
                opcode: Opcode::$extension,
                mnemonic: stringify!($extension),
                id: $extension_id,
                group: OpcodeGroup::$extension_group,
                has_width: false,
                subop: Some($subop),
                operands: &[$($extension_operand),*],
            },)*)*
        ];

        impl Opcode {
            /// Resolves a standalone opcode. Extension prefixes require a subopcode.
            pub const fn from_id(id: u8) -> Option<Self> {
                match id {
                    $($id => Some(Self::$name),)*
                    _ => None,
                }
            }

            const fn from_extension(id: u8, subop: i64) -> Option<Self> {
                match (id, subop) {
                    $($(($extension_id, $subop) => Some(Self::$extension),)*)*
                    _ => None,
                }
            }

            pub fn spec(self) -> &'static OpcodeSpec {
                &OPCODE_SPECS[self as usize]
            }
        }
    };
}

use OperandKind::{Addr as A, ModeImmediate as IW, Quantity as Q, WordImmediate as I27};

const TGT: OperandKind = OperandKind::Target { allow_next: false };
const BRANCH_TGT: OperandKind = OperandKind::Target { allow_next: true };

define_opcodes! {
    FILL = 0, Data, true, [A, IW, Q];
    COPY = 1, Data, false, [A, A, Q];
    ADD = 9, Arithmetic, true, [A, A, A, Q];
    SUB = 10, Arithmetic, true, [A, A, A, Q];
    MUL = 11, Arithmetic, true, [A, A, A, Q];
    DIV = 12, Arithmetic, true, [A, A, A, Q];
    REM = 13, Arithmetic, true, [A, A, A, Q];
    NEG = 14, Arithmetic, true, [A, A, Q];
    ABS = 15, Arithmetic, true, [A, A, Q];
    SIGN = 16, Arithmetic, true, [A, A, Q];
    ADDO = 18, ExtendedPrecision, true, [A, A, A, A, Q];
    SUBO = 19, ExtendedPrecision, true, [A, A, A, A, Q];
    ADDC = 20, ExtendedPrecision, true, [A, A, A, A, A, Q];
    SUBC = 21, ExtendedPrecision, true, [A, A, A, A, A, Q];
    MULW = 22, ExtendedPrecision, true, [A, A, A, A, Q];
    DIVR = 23, ExtendedPrecision, true, [A, A, A, A, Q];
    NOT = 27, Logic, false, [A, A, Q];
    AND = 28, Logic, false, [A, A, A, Q];
    OR = 29, Logic, false, [A, A, A, Q];
    XOR = 30, Logic, false, [A, A, A, Q];
    LUT3 = 31, Logic, false, [A, A, A, A, A, Q];
    SHL = 36, Shift, true, [A, A, Q, Q];
    SHR = 37, Shift, true, [A, A, Q, Q];
    ROL = 38, Shift, true, [A, A, Q, Q];
    ROR = 39, Shift, true, [A, A, Q, Q];
    REV = 40, Shift, true, [A, A, Q];
    CMP = 45, Relation, true, [A, A, A, Q];
    EQ = 46, Relation, true, [A, A, A, Q];
    SEL3 = 47, Relation, true, [A, A, A, A, A, Q];
    SUM = 54, Reduction, true, [A, A, Q];
    DOT = 55, Reduction, true, [A, A, A, Q];
    TDOT = 56, Reduction, true, [A, A, A, Q];
    JMP = 63, ControlFlow, false, [TGT];
    JAL = 64, ControlFlow, false, [A, TGT];
    BR3 = 65, ControlFlow, false, [A, BRANCH_TGT, BRANCH_TGT, BRANCH_TGT];
    BRS = 66, ControlFlow, true, [A, BRANCH_TGT, BRANCH_TGT, BRANCH_TGT];
    BRCMP = 67, ControlFlow, true, [A, A, BRANCH_TGT, BRANCH_TGT, BRANCH_TGT];
    NOP = 72, System, false, [];
    HALT = 73, System, false, [];
    TRAP = 74, System, false, [I27];
    SYSCALL = 75, System, false, [A, A];
    @Float = FLOAT_OPCODE_ID {
        FADD = 0, [A, A, A, Q];
        FSUB = 1, [A, A, A, Q];
        FMUL = 2, [A, A, A, Q];
        FDIV = 3, [A, A, A, Q];
        FNEG = 4, [A, A, Q];
        FABS = 5, [A, A, Q];
        FSQRT = 6, [A, A, Q];
        FCMP = 7, [A, A, A, A, Q];
        FCLASS = 8, [A, A, Q];
        ITOF = 9, [A, A, Q];
        FTOI = 10, [A, A, Q];
        FCVT = 11, [A, A, Q];
    }
    @Concurrency = CONCURRENCY_OPCODE_ID {
        CAS = 0, [A, A, A, A, A];
        XCHG = 1, [A, A, A];
        SPAWN = 2, [A, TGT, A];
        JOIN = 3, [A, A];
        CID = 4, [A];
        YIELD = 5, [];
        GETFP = 6, [A];
        SETFP = 7, [A];
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddrDesc {
    Absolute27(i64),
    Absolute9(i16),
    PcRelative27(i64),
    PcRelative9(i16),
    IndirectAbsolute27(i64),
    IndirectAbsolute9(i16),
    IndirectPcRelative27(i64),
    IndirectPcRelative9(i16),
    FpRelative27(i64),
    FpRelative9(i16),
    IndirectFpRelative9(i16),
    IndirectFpRelative27(i64),
}

impl AddrDesc {
    fn fields(self) -> (Option<i64>, i64, i64) {
        match self {
            Self::Absolute27(value) => (None, -4, value),
            Self::Absolute9(value) => (None, -3, i64::from(value)),
            Self::PcRelative27(value) => (None, -2, value),
            Self::PcRelative9(value) => (None, -1, i64::from(value)),
            Self::IndirectAbsolute27(value) => (None, 0, value),
            Self::IndirectAbsolute9(value) => (None, 1, i64::from(value)),
            Self::IndirectPcRelative27(value) => (None, 2, value),
            Self::IndirectPcRelative9(value) => (None, 3, i64::from(value)),
            Self::FpRelative27(value) => (Some(4), -2, value),
            Self::FpRelative9(value) => (Some(4), -1, value.into()),
            Self::IndirectFpRelative9(value) => (Some(4), 1, value.into()),
            Self::IndirectFpRelative27(value) => (Some(4), 2, value),
        }
    }

    fn field_width(tag: i64) -> usize {
        // Each 27T form has an even tag followed by its 9T counterpart.
        if tag % 2 == 0 {
            27
        } else {
            9
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetDesc {
    Addr(AddrDesc),
    Next,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QtyDesc {
    Imm9(i16),
    Imm27(i64),
    Indirect(AddrDesc),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operand {
    Addr(AddrDesc),
    Target(TargetDesc),
    Quantity(QtyDesc),
    Immediate(i64),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Instruction {
    pub opcode: Opcode,
    pub mode: InstructionMode,
    pub operands: Vec<Operand>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DecodedInstruction {
    pub opcode: Opcode,
    pub mode: InstructionMode,
    pub operands: [Operand; MAX_OPERANDS],
    pub operand_len: u8,
    pub len: usize,
}

impl DecodedInstruction {
    pub(crate) const DUMMY: Self = Self {
        opcode: Opcode::NOP,
        mode: InstructionMode::Int(Width::W27),
        operands: [Operand::Immediate(0); MAX_OPERANDS],
        operand_len: 0,
        len: 0,
    };

    #[inline(always)]
    pub(crate) fn operands(&self) -> &[Operand] {
        &self.operands[..self.operand_len as usize]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstructionMode {
    /// W27 encodes Mode 0, including for opcodes without a width mode.
    Int(Width),
    /// For FCVT this is the source format.
    Float(FloatFormat),
}

impl InstructionMode {
    pub(crate) fn int_width(self) -> Width {
        match self {
            Self::Int(width) => width,
            Self::Float(_) => unreachable!("integer width requested for a float mode"),
        }
    }
}

const MODE_WIDTHS: [Width; 4] = [Width::W27, Width::W1, Width::W3, Width::W9];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DecodeError<E> {
    Fetch(E),
    IllegalInstruction,
}

impl<E: fmt::Display> fmt::Display for DecodeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(error) => write!(f, "instruction fetch failed: {error}"),
            Self::IllegalInstruction => f.write_str("illegal instruction"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for DecodeError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetch(error) => Some(error),
            Self::IllegalInstruction => None,
        }
    }
}

struct Decoder<'a, F> {
    fetch: &'a mut F,
    length: usize,
}

impl<F, E> Decoder<'_, F>
where
    F: FnMut(&mut [Trit]) -> Result<(), DecodeError<E>>,
{
    fn field(&mut self, width: usize) -> Result<i64, DecodeError<E>> {
        let mut buf = [0_i8; 27];
        let slice = &mut buf[..width];
        (self.fetch)(slice)?;
        for &trit in slice.iter() {
            if validate_trit(trit).is_err() {
                return Err(DecodeError::IllegalInstruction);
            }
        }
        let value = decode_int_unchecked(slice);
        self.length += width;
        Ok(value)
    }

    fn target(&mut self, allow_next: bool) -> Result<TargetDesc, DecodeError<E>> {
        let tag = self.field(2)?;
        if tag == 4 {
            return Ok(TargetDesc::Addr(match self.field(2)? {
                -2 => AddrDesc::FpRelative27(self.field(27)?),
                -1 => AddrDesc::FpRelative9(self.field(9)? as i16),
                0 if allow_next => return Ok(TargetDesc::Next),
                1 => AddrDesc::IndirectFpRelative9(self.field(9)? as i16),
                2 => AddrDesc::IndirectFpRelative27(self.field(27)?),
                _ => return Err(DecodeError::IllegalInstruction),
            }));
        }
        let value = self.field(AddrDesc::field_width(tag))?;
        Ok(TargetDesc::Addr(match tag {
            -4 => AddrDesc::Absolute27(value),
            -3 => AddrDesc::Absolute9(value as i16),
            -2 => AddrDesc::PcRelative27(value),
            -1 => AddrDesc::PcRelative9(value as i16),
            0 => AddrDesc::IndirectAbsolute27(value),
            1 => AddrDesc::IndirectAbsolute9(value as i16),
            2 => AddrDesc::IndirectPcRelative27(value),
            3 => AddrDesc::IndirectPcRelative9(value as i16),
            _ => unreachable!(),
        }))
    }

    fn address(&mut self) -> Result<AddrDesc, DecodeError<E>> {
        match self.target(false)? {
            TargetDesc::Addr(address) => Ok(address),
            TargetDesc::Next => unreachable!(),
        }
    }

    fn operand(
        &mut self,
        kind: OperandKind,
        mode: InstructionMode,
    ) -> Result<Operand, DecodeError<E>> {
        Ok(match kind {
            OperandKind::Addr => Operand::Addr(self.address()?),
            OperandKind::Target { allow_next } => Operand::Target(self.target(allow_next)?),
            OperandKind::Quantity => Operand::Quantity(match self.field(1)? {
                -1 => QtyDesc::Imm9(self.field(9)? as i16),
                0 => QtyDesc::Indirect(self.address()?),
                1 => QtyDesc::Imm27(self.field(27)?),
                _ => unreachable!(),
            }),
            OperandKind::ModeImmediate => {
                Operand::Immediate(self.field(mode.int_width().trits() as usize)?)
            }
            OperandKind::WordImmediate => Operand::Immediate(self.field(27)?),
        })
    }
}

pub(crate) fn decode_instruction_into<F, E>(
    fetch: &mut F,
) -> Result<DecodedInstruction, DecodeError<E>>
where
    F: FnMut(&mut [Trit]) -> Result<(), E>,
{
    let mut wrapped = |buf: &mut [Trit]| fetch(buf).map_err(DecodeError::Fetch);
    decode_with_callback(&mut wrapped)
}

fn decode_with_callback<F, E>(fetch: &mut F) -> Result<DecodedInstruction, DecodeError<E>>
where
    F: FnMut(&mut [Trit]) -> Result<(), DecodeError<E>>,
{
    let mut decoder = Decoder { fetch, length: 0 };
    let id = (decoder.field(4)? + 40) as u8;
    let (opcode, mode) = match id {
        FLOAT_OPCODE_ID | CONCURRENCY_OPCODE_ID => {
            let mode = match (id, decoder.field(2)?) {
                (FLOAT_OPCODE_ID, 0) => InstructionMode::Float(FloatFormat::Float27),
                (FLOAT_OPCODE_ID, 1) => InstructionMode::Float(FloatFormat::Float54),
                (CONCURRENCY_OPCODE_ID, 0) => InstructionMode::Int(Width::W27),
                _ => return Err(DecodeError::IllegalInstruction),
            };
            let opcode = Opcode::from_extension(id, decoder.field(3)?)
                .ok_or(DecodeError::IllegalInstruction)?;
            (opcode, mode)
        }
        _ => {
            let opcode = Opcode::from_id(id).ok_or(DecodeError::IllegalInstruction)?;
            let mode = decoder.field(2)?;
            if !opcode.spec().has_width && mode != 0 {
                return Err(DecodeError::IllegalInstruction);
            }
            let width = *MODE_WIDTHS
                .get(mode as usize)
                .ok_or(DecodeError::IllegalInstruction)?;
            (opcode, InstructionMode::Int(width))
        }
    };
    let spec = opcode.spec();
    let mut operands = [Operand::Immediate(0); MAX_OPERANDS];
    for (slot, &kind) in operands.iter_mut().zip(spec.operands.iter()) {
        *slot = decoder.operand(kind, mode)?;
    }
    Ok(DecodedInstruction {
        opcode,
        mode,
        operands,
        operand_len: spec.operands.len() as u8,
        len: decoder.length,
    })
}

/// Each callback reads exactly one field of the requested width and advances its cursor.
/// The first invalid field or fetch error terminates decoding without further reads.
pub fn decode_instruction<F, E>(fetch: &mut F) -> Result<(Instruction, usize), DecodeError<E>>
where
    F: FnMut(usize) -> Result<Vec<Trit>, E>,
{
    let mut wrapped = |buf: &mut [Trit]| {
        let data = fetch(buf.len()).map_err(DecodeError::Fetch)?;
        if data.len() != buf.len() {
            return Err(DecodeError::IllegalInstruction);
        }
        buf.copy_from_slice(&data);
        Ok(())
    };
    let decoded = decode_with_callback(&mut wrapped)?;
    Ok((
        Instruction {
            opcode: decoded.opcode,
            mode: decoded.mode,
            operands: decoded.operands().to_vec(),
        },
        decoded.len,
    ))
}

fn encode_field(out: &mut Vec<Trit>, value: i64, width: usize) {
    out.extend(encode_balanced_i64(value, width).expect("instruction field does not fit"));
}

fn encode_address(out: &mut Vec<Trit>, addr: AddrDesc) {
    let (prefix, tag, value) = addr.fields();
    if let Some(prefix) = prefix {
        encode_field(out, prefix, 2);
    }
    encode_field(out, tag, 2);
    encode_field(out, value, AddrDesc::field_width(tag));
}

/// Encodes an instruction. Panics if its mode or operands do not match its opcode's signature.
pub fn encode_instruction(instruction: &Instruction) -> Vec<Trit> {
    let spec = instruction.opcode.spec();
    let mode = match (instruction.mode, spec.group) {
        (InstructionMode::Float(FloatFormat::Float27), OpcodeGroup::Float) => 0,
        (InstructionMode::Float(FloatFormat::Float54), OpcodeGroup::Float) => 1,
        (InstructionMode::Int(width), group)
            if group != OpcodeGroup::Float && (spec.has_width || width == Width::W27) =>
        {
            MODE_WIDTHS.iter().position(|&w| w == width).unwrap() as i64
        }
        _ => panic!("illegal mode for {}", spec.mnemonic),
    };
    assert_eq!(
        spec.operands.len(),
        instruction.operands.len(),
        "wrong operand count for {}",
        spec.mnemonic
    );

    let mut trits = Vec::new();
    encode_field(&mut trits, i64::from(spec.id) - 40, 4);
    encode_field(&mut trits, mode, 2);
    if let Some(subop) = spec.subop {
        encode_field(&mut trits, subop.into(), 3);
    }
    for (&kind, &operand) in spec.operands.iter().zip(&instruction.operands) {
        match (kind, operand) {
            (OperandKind::Addr, Operand::Addr(addr))
            | (OperandKind::Target { .. }, Operand::Target(TargetDesc::Addr(addr))) => {
                encode_address(&mut trits, addr);
            }
            (OperandKind::Target { allow_next: true }, Operand::Target(TargetDesc::Next)) => {
                encode_field(&mut trits, 4, 2);
                encode_field(&mut trits, 0, 2);
            }
            (OperandKind::Quantity, Operand::Quantity(qty)) => match qty {
                QtyDesc::Imm9(value) => {
                    encode_field(&mut trits, -1, 1);
                    encode_field(&mut trits, i64::from(value), 9);
                }
                QtyDesc::Imm27(value) => {
                    encode_field(&mut trits, 1, 1);
                    encode_field(&mut trits, value, 27);
                }
                QtyDesc::Indirect(addr) => {
                    encode_field(&mut trits, 0, 1);
                    encode_address(&mut trits, addr);
                }
            },
            (OperandKind::ModeImmediate, Operand::Immediate(value)) => {
                encode_field(
                    &mut trits,
                    value,
                    instruction.mode.int_width().trits() as usize,
                );
            }
            (OperandKind::WordImmediate, Operand::Immediate(value)) => {
                encode_field(&mut trits, value, 27);
            }
            _ => panic!("invalid operand for {}", spec.mnemonic),
        }
    }
    trits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::H;
    use crate::memory::{Memory, MemoryError, MemoryRegion, Permissions};

    fn decode_slice(trits: &[Trit]) -> Result<(Instruction, usize), DecodeError<(usize, usize)>> {
        let mut cursor = 0;
        decode_instruction(&mut |n| {
            let field = trits.get(cursor..cursor + n).ok_or((cursor, n))?;
            cursor += n;
            Ok(field.to_vec())
        })
    }

    fn header(id: u8, mode: i64) -> Vec<Trit> {
        let mut trits = encode_balanced_i64(i64::from(id) - 40, 4).unwrap();
        trits.extend(encode_balanced_i64(mode, 2).unwrap());
        trits
    }

    fn address_forms() -> [AddrDesc; 8] {
        [
            AddrDesc::Absolute27(2),
            AddrDesc::Absolute9(2),
            AddrDesc::PcRelative27(-2),
            AddrDesc::PcRelative9(-2),
            AddrDesc::IndirectAbsolute27(-9_841),
            AddrDesc::IndirectAbsolute9(-9_841),
            AddrDesc::IndirectPcRelative27(9_841),
            AddrDesc::IndirectPcRelative9(9_841),
        ]
    }

    #[test]
    fn opcode_table_matches_the_specification_and_round_trips_all_modes() {
        use OpcodeGroup::*;
        let groups = [
            (Data, 0, "FILL:AIQ COPY:aaQ"),
            (
                Arithmetic,
                9,
                "ADD:AAAQ SUB:AAAQ MUL:AAAQ DIV:AAAQ REM:AAAQ NEG:AAQ ABS:AAQ SIGN:AAQ",
            ),
            (
                ExtendedPrecision,
                18,
                "ADDO:AAAAQ SUBO:AAAAQ ADDC:AAAAAQ SUBC:AAAAAQ MULW:AAAAQ DIVR:AAAAQ",
            ),
            (Logic, 27, "NOT:aaQ AND:aaaQ OR:aaaQ XOR:aaaQ LUT3:aaaaaQ"),
            (Shift, 36, "SHL:AAQQ SHR:AAQQ ROL:AAQQ ROR:AAQQ REV:AAQ"),
            (Relation, 45, "CMP:AAAQ EQ:AAAQ SEL3:AAAAAQ"),
            (Reduction, 54, "SUM:AAQ DOT:AAAQ TDOT:AAAQ"),
            (
                ControlFlow,
                63,
                "JMP:j JAL:aj BR3:attt BRS:ATTT BRCMP:AATTT",
            ),
            (System, 72, "NOP: HALT: TRAP:i SYSCALL:aa"),
        ];
        let mut checked = 0;
        let addresses = address_forms();
        for (group, first_id, entries) in groups {
            for (offset, entry) in entries.split_whitespace().enumerate() {
                let (mnemonic, signature) = entry.split_once(':').unwrap();
                let id = first_id + offset as u8;
                let opcode = Opcode::from_id(id).unwrap();
                let spec = opcode.spec();
                let has_width = signature.contains('A');
                assert_eq!(
                    (
                        spec.opcode,
                        spec.id,
                        spec.group,
                        spec.mnemonic,
                        spec.has_width
                    ),
                    (opcode, id, group, mnemonic, has_width)
                );
                assert_eq!(spec.operands.len(), signature.len());
                assert_eq!(&OPCODE_SPECS[checked], spec);
                checked += 1;
                for (mode, width) in [Width::W27, Width::W1, Width::W3, Width::W9]
                    .into_iter()
                    .enumerate()
                {
                    if mode != 0 && !has_width {
                        continue;
                    }
                    let mut expected = header(id, mode as i64);
                    let mut operands = Vec::new();
                    for (i, field) in signature.bytes().enumerate() {
                        let addr = addresses[i];
                        let (kind, operand) = match field {
                            b'A' | b'a' => {
                                encode_address(&mut expected, addr);
                                (A, Operand::Addr(addr))
                            }
                            b'Q' => {
                                expected.push(-1);
                                expected.extend(encode_balanced_i64((i + 1) as i64, 9).unwrap());
                                (Q, Operand::Quantity(QtyDesc::Imm9((i + 1) as i16)))
                            }
                            b'j' => {
                                encode_address(&mut expected, addr);
                                (TGT, Operand::Target(TargetDesc::Addr(addr)))
                            }
                            b'T' | b't' => {
                                expected.extend([1, 1, 0, 0]);
                                (BRANCH_TGT, Operand::Target(TargetDesc::Next))
                            }
                            b'I' | b'i' => {
                                let field_width = if field == b'I' { width } else { Width::W27 };
                                expected.extend(vec![-1; field_width.trits() as usize]);
                                let kind = if field == b'I' { IW } else { I27 };
                                (kind, Operand::Immediate(-field_width.half_bound()))
                            }
                            _ => unreachable!(),
                        };
                        assert_eq!(spec.operands[i], kind);
                        operands.push(operand);
                    }
                    let instruction = Instruction {
                        opcode,
                        mode: InstructionMode::Int(width),
                        operands,
                    };
                    assert_eq!(encode_instruction(&instruction), expected);
                    assert!(
                        (MIN_INSTRUCTION_TRITS..=MAX_INSTRUCTION_TRITS).contains(&expected.len())
                    );
                    let length = expected.len();
                    expected.push(0);
                    assert_eq!(decode_slice(&expected), Ok((instruction, length)));
                }
            }
        }
        assert_eq!(checked, 41);
    }

    #[test]
    fn descriptor_tags_and_widths_round_trip_without_canonicalization() {
        for (i, addr) in address_forms().into_iter().enumerate() {
            let (tag, width, value) = [
                (-4, 27, 2),
                (-3, 9, 2),
                (-2, 27, -2),
                (-1, 9, -2),
                (0, 27, -9_841),
                (1, 9, -9_841),
                (2, 27, 9_841),
                (3, 9, 9_841),
            ][i];
            let mut addr_fields = encode_balanced_i64(tag, 2).unwrap();
            addr_fields.extend(encode_balanced_i64(value, width).unwrap());

            let jump = Instruction {
                opcode: Opcode::JMP,
                mode: InstructionMode::Int(Width::W27),
                operands: vec![Operand::Target(TargetDesc::Addr(addr))],
            };
            let mut expected = header(63, 0);
            expected.extend_from_slice(&addr_fields);
            assert_eq!(encode_instruction(&jump), expected);
            assert_eq!(decode_slice(&expected), Ok((jump, expected.len())));

            for (qty, mark, imm) in [
                (QtyDesc::Imm9(9_841), -1, Some((9_841, 9))),
                (QtyDesc::Imm27(9_841), 1, Some((9_841, 27))),
                (QtyDesc::Imm27(H), 1, Some((H, 27))),
                (QtyDesc::Indirect(addr), 0, None),
            ] {
                let fill = Instruction {
                    opcode: Opcode::FILL,
                    mode: InstructionMode::Int(Width::W1),
                    operands: vec![
                        Operand::Addr(addr),
                        Operand::Immediate(1),
                        Operand::Quantity(qty),
                    ],
                };
                let mut expected = header(0, 1);
                expected.extend_from_slice(&addr_fields);
                expected.extend([1, mark]);
                if let Some((value, width)) = imm {
                    expected.extend(encode_balanced_i64(value, width).unwrap());
                } else {
                    expected.extend_from_slice(&addr_fields);
                }
                assert_eq!(encode_instruction(&fill), expected);
                assert_eq!(decode_slice(&expected), Ok((fill, expected.len())));
            }
        }
    }

    #[test]
    fn reserved_opcodes_and_illegal_modes_are_rejected() {
        let mut reserved = 0;
        for id in 0..=80 {
            if !OPCODE_SPECS.iter().any(|spec| spec.id == id) {
                let mut trits = header(id, 0);
                trits.truncate(4);
                assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
                reserved += 1;
            }
        }
        assert_eq!(reserved, 38);
        assert_eq!(Opcode::from_id(CONCURRENCY_OPCODE_ID), None);
        assert_eq!(Opcode::from_id(80), None);
        for spec in OPCODE_SPECS.iter().filter(|spec| spec.subop.is_none()) {
            for mode in -4..=4 {
                if !(0..=3).contains(&mode) || (!spec.has_width && mode != 0) {
                    assert_eq!(
                        decode_slice(&header(spec.id, mode)),
                        Err(DecodeError::IllegalInstruction)
                    );
                }
            }
        }
    }

    #[test]
    fn float_subopcodes_match_the_wire_format_in_both_modes() {
        let signatures = [
            ("FADD", 3),
            ("FSUB", 3),
            ("FMUL", 3),
            ("FDIV", 3),
            ("FNEG", 2),
            ("FABS", 2),
            ("FSQRT", 2),
            ("FCMP", 4),
            ("FCLASS", 2),
            ("ITOF", 2),
            ("FTOI", 2),
            ("FCVT", 2),
        ];
        let specs = OPCODE_SPECS
            .iter()
            .filter(|spec| spec.group == OpcodeGroup::Float);
        assert_eq!(specs.clone().count(), signatures.len());
        for (subop, (spec, (mnemonic, addresses))) in specs.zip(signatures).enumerate() {
            assert_eq!(
                (spec.id, spec.subop, spec.mnemonic),
                (78, Some(subop as u8), mnemonic)
            );
            assert_eq!(spec.operands[..addresses], vec![A; addresses]);
            assert_eq!(&spec.operands[addresses..], &[Q]);
            for (mode, format) in [FloatFormat::Float27, FloatFormat::Float54]
                .into_iter()
                .enumerate()
            {
                let mut expected = header(78, mode as i64);
                expected.extend(encode_balanced_i64(subop as i64, 3).unwrap());
                for _ in 0..addresses {
                    expected.extend([-1; 29]); // Absolute27(-H)
                }
                expected.extend([0, -1, -1]);
                expected.extend([1; 27]); // Indirect(Absolute27(H))
                let mut operands = vec![Operand::Addr(AddrDesc::Absolute27(-H)); addresses];
                operands.push(Operand::Quantity(QtyDesc::Indirect(AddrDesc::Absolute27(
                    H,
                ))));
                let instruction = Instruction {
                    opcode: spec.opcode,
                    mode: InstructionMode::Float(format),
                    operands,
                };
                assert_eq!(encode_instruction(&instruction), expected);
                assert_eq!(
                    decode_slice(&expected),
                    Ok((instruction, 9 + addresses * 29 + 30))
                );
                for (end, cursor, width) in [(4, 4, 2), (6, 6, 3), (9, 9, 2)] {
                    assert_eq!(
                        decode_slice(&expected[..end]),
                        Err(DecodeError::Fetch((cursor, width)))
                    );
                }
            }
        }
        assert_eq!(9 + 4 * 29 + 30, 155);
        assert_eq!(MAX_INSTRUCTION_TRITS, 193);
    }

    #[test]
    fn float_header_rejects_each_invalid_field_before_fetching_the_next() {
        for mode in (-4..=4).filter(|mode| !matches!(mode, 0 | 1)) {
            assert_eq!(
                decode_slice(&header(78, mode)),
                Err(DecodeError::IllegalInstruction)
            );
        }
        for mode in [0, 1] {
            for subop in (-13..=13).filter(|subop| !(0..=11).contains(subop)) {
                let mut trits = header(78, mode);
                trits.extend(encode_balanced_i64(subop, 3).unwrap());
                assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
            }
        }
    }

    #[test]
    fn concurrency_instructions_match_the_wire_format_and_fetch_fields_in_order() {
        use Opcode::*;
        let signatures: &[(Opcode, &str, &[OperandKind], usize)] = &[
            (CAS, "CAS", &[A, A, A, A, A], 154),
            (XCHG, "XCHG", &[A, A, A], 96),
            (SPAWN, "SPAWN", &[A, TGT, A], 96),
            (JOIN, "JOIN", &[A, A], 67),
            (CID, "CID", &[A], 38),
            (YIELD, "YIELD", &[], 9),
            (GETFP, "GETFP", &[A], 38),
            (SETFP, "SETFP", &[A], 38),
        ];
        let addresses = [
            (AddrDesc::Absolute27(-H), -4, -H),
            (AddrDesc::PcRelative27(9), -2, 9),
            (AddrDesc::IndirectAbsolute27(11), 0, 11),
            (AddrDesc::IndirectPcRelative27(-12), 2, -12),
            (AddrDesc::Absolute27(H), -4, H),
        ];
        assert_eq!(OPCODE_SPECS.len(), 61);
        assert_eq!(
            OPCODE_SPECS
                .iter()
                .filter(|spec| spec.group == OpcodeGroup::Concurrency)
                .count(),
            signatures.len()
        );
        for (subop, &(opcode, mnemonic, kinds, len)) in signatures.iter().enumerate() {
            assert_eq!(
                *opcode.spec(),
                OpcodeSpec {
                    opcode,
                    mnemonic,
                    id: 79,
                    group: OpcodeGroup::Concurrency,
                    has_width: false,
                    subop: Some(subop as u8),
                    operands: kinds,
                }
            );
            let mut expected = vec![0, 1, 1, 1, 0, 0]; // Opcode +39, Mode 0
            expected.extend(encode_balanced_i64(subop as i64, 3).unwrap());
            let mut operands = Vec::new();
            let mut widths = vec![4, 2, 3];
            for (&kind, (addr, tag, value)) in kinds.iter().zip(addresses) {
                expected.extend(encode_balanced_i64(tag, 2).unwrap());
                expected.extend(encode_balanced_i64(value, 27).unwrap());
                widths.extend([2, 27]);
                operands.push(if kind == TGT {
                    Operand::Target(TargetDesc::Addr(addr))
                } else {
                    Operand::Addr(addr)
                });
            }
            let instruction = Instruction {
                opcode,
                mode: InstructionMode::Int(Width::W27),
                operands,
            };
            assert_eq!(encode_instruction(&instruction), expected);
            assert_eq!(decode_slice(&expected), Ok((instruction, len)));
            let mut cursor = 0;
            for width in widths {
                assert_eq!(
                    decode_slice(&expected[..cursor + width - 1]),
                    Err(DecodeError::Fetch((cursor, width)))
                );
                cursor += width;
            }
        }
    }

    #[test]
    fn concurrency_decoder_rejects_illegal_mode_subop_and_spawn_next() {
        for mode in (-4..=4).filter(|&mode| mode != 0) {
            assert_eq!(
                decode_slice(&header(CONCURRENCY_OPCODE_ID, mode)),
                Err(DecodeError::IllegalInstruction)
            );
        }
        for subop in (-13..=13).filter(|subop| !(0..=7).contains(subop)) {
            let mut trits = header(CONCURRENCY_OPCODE_ID, 0);
            trits.extend(encode_balanced_i64(subop, 3).unwrap());
            assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
        }

        let mut trits = header(CONCURRENCY_OPCODE_ID, 0);
        trits.extend(encode_balanced_i64(2, 3).unwrap());
        encode_address(&mut trits, AddrDesc::Absolute9(0));
        trits.extend([1, 1, 0, 0]); // next
        assert_eq!(decode_slice(&trits), Err(DecodeError::IllegalInstruction));
    }

    #[test]
    fn concurrency_encoder_rejects_illegal_modes_and_spawn_next() {
        for mode in [
            InstructionMode::Int(Width::W1),
            InstructionMode::Int(Width::W3),
            InstructionMode::Int(Width::W9),
            InstructionMode::Float(FloatFormat::Float27),
            InstructionMode::Float(FloatFormat::Float54),
        ] {
            assert!(
                std::panic::catch_unwind(|| encode_instruction(&Instruction {
                    opcode: Opcode::YIELD,
                    mode,
                    operands: vec![],
                }))
                .is_err()
            );
        }
        assert!(
            std::panic::catch_unwind(|| encode_instruction(&Instruction {
                opcode: Opcode::SPAWN,
                mode: InstructionMode::Int(Width::W27),
                operands: vec![
                    Operand::Addr(AddrDesc::Absolute9(0)),
                    Operand::Target(TargetDesc::Next),
                    Operand::Addr(AddrDesc::Absolute9(0)),
                ],
            }))
            .is_err()
        );
    }

    #[test]
    fn next_is_rejected_for_jumps_and_plain_addresses() {
        let mut jmp = header(63, 0);
        jmp.extend([1, 1, 0, 0]);
        assert_eq!(decode_slice(&jmp), Err(DecodeError::IllegalInstruction));

        let mut jal = header(64, 0);
        encode_address(&mut jal, AddrDesc::Absolute9(0));
        jal.extend([1, 1, 0, 0]);
        assert_eq!(decode_slice(&jal), Err(DecodeError::IllegalInstruction));

        let mut fill = header(0, 0);
        fill.extend([1, 1, 0, 0]);
        assert_eq!(decode_slice(&fill), Err(DecodeError::IllegalInstruction));

        let mut indirect_qty = header(0, 1);
        encode_address(&mut indirect_qty, AddrDesc::Absolute9(0));
        indirect_qty.extend([1, 0, 1, 1, 0, 0]);
        assert_eq!(
            decode_slice(&indirect_qty),
            Err(DecodeError::IllegalInstruction)
        );
    }

    #[test]
    fn decoder_requests_one_field_at_a_time_and_preserves_fetch_errors() {
        let fill = Instruction {
            opcode: Opcode::FILL,
            mode: InstructionMode::Int(Width::W3),
            operands: vec![
                Operand::Addr(AddrDesc::PcRelative9(3)),
                Operand::Immediate(-13),
                Operand::Quantity(QtyDesc::Indirect(AddrDesc::IndirectAbsolute27(-H))),
            ],
        };
        let fields = [4, 2, 2, 9, 3, 1, 2, 27];
        let trits = encode_instruction(&fill);
        let mut cursor = 0;
        let mut requests = Vec::new();
        let decoded = decode_instruction(&mut |n| -> Result<_, (usize, usize)> {
            requests.push(n);
            let field = trits.get(cursor..cursor + n).ok_or((cursor, n))?;
            cursor += n;
            Ok(field.to_vec())
        });
        assert_eq!(requests, fields);
        assert_eq!(decoded, Ok((fill, trits.len())));
        let mut cursor = 0;
        for n in fields {
            assert_eq!(
                decode_slice(&trits[..cursor + n - 1]),
                Err(DecodeError::Fetch((cursor, n)))
            );
            cursor += n;
        }
        let mut invalid_trit = trits;
        invalid_trit[3] = 2;
        assert_eq!(
            decode_slice(&invalid_trit[..4]),
            Err(DecodeError::IllegalInstruction)
        );
        assert_eq!(
            decode_instruction(&mut |_| Ok::<_, ()>(vec![0; 3])),
            Err(DecodeError::IllegalInstruction)
        );
    }

    #[test]
    fn minimum_maximum_and_shift_instruction_lengths() {
        for opcode in [
            Opcode::NOP,
            Opcode::HALT,
            Opcode::ADDC,
            Opcode::SUBC,
            Opcode::LUT3,
            Opcode::SEL3,
            Opcode::SHL,
            Opcode::SHR,
            Opcode::ROL,
            Opcode::ROR,
        ] {
            let mut operands = Vec::new();
            let addr = Operand::Addr(AddrDesc::IndirectFpRelative27(-H));
            let qty = Operand::Quantity(QtyDesc::Indirect(AddrDesc::IndirectFpRelative27(H)));
            let length = match opcode {
                Opcode::NOP | Opcode::HALT => MIN_INSTRUCTION_TRITS,
                Opcode::SHL | Opcode::SHR | Opcode::ROL | Opcode::ROR => {
                    operands.extend([addr, addr, qty, qty]);
                    132
                }
                _ => {
                    operands.extend([addr; 5]);
                    operands.push(qty);
                    MAX_INSTRUCTION_TRITS
                }
            };
            let instruction = Instruction {
                opcode,
                mode: InstructionMode::Int(Width::W27),
                operands,
            };
            let trits = encode_instruction(&instruction);
            assert_eq!(trits.len(), length);
            assert_eq!(decode_slice(&trits), Ok((instruction, length)));
        }
    }

    #[test]
    fn decoder_uses_execute_permission_and_checks_complete_field_ranges() {
        let mut memory = Memory::new();
        let nop = header(72, 0);
        let exec = Permissions {
            exec: true,
            ..Permissions::default()
        };
        let no_exec = Permissions {
            read: true,
            ..Permissions::default()
        };
        memory
            .load_region(
                MemoryRegion {
                    start: -3,
                    len: 2,
                    perms: exec,
                },
                &nop[..2],
            )
            .unwrap();
        memory
            .load_region(
                MemoryRegion {
                    start: -1,
                    len: 4,
                    perms: exec,
                },
                &nop[2..],
            )
            .unwrap();
        memory
            .load_region(
                MemoryRegion {
                    start: H - 4,
                    len: 4,
                    perms: exec,
                },
                &nop[..4],
            )
            .unwrap();
        memory
            .load_region(
                MemoryRegion {
                    start: 10,
                    len: 4,
                    perms: exec,
                },
                &nop[..4],
            )
            .unwrap();
        memory
            .load_region(
                MemoryRegion {
                    start: 14,
                    len: 2,
                    perms: no_exec,
                },
                &nop[4..],
            )
            .unwrap();
        let fetch_at = |mut pc| {
            decode_instruction(&mut |n| {
                let trits = memory.fetch_trits(pc, n)?;
                pc += n as i128;
                Ok(trits)
            })
        };
        assert_eq!(
            fetch_at(-3).map(|(inst, n)| (inst.opcode, n)),
            Ok((Opcode::NOP, 6))
        );
        assert_eq!(
            fetch_at(i128::from(H) - 4),
            Err(DecodeError::Fetch(MemoryError::AddressOverflow(
                i128::from(H) + 1
            )))
        );
        assert_eq!(
            fetch_at(10),
            Err(DecodeError::Fetch(MemoryError::AccessViolation(14)))
        );
    }
}
