//! Instruction metadata and field-by-field Tritcode encoding.

use std::fmt;

use crate::btf::FloatFormat;
use crate::core::{Trit, Width, decode_int_unchecked, encode_balanced_i64, validate_trit};

pub const MIN_INSTRUCTION_TRITS: usize = 6;
pub const MAX_INSTRUCTION_TRITS: usize = 193;
pub(crate) const MAX_OPERANDS: usize = 6;
pub const FLOAT_OPCODE_ID: u8 = 78;
pub const CONCURRENCY_OPCODE_ID: u8 = 79;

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
        if tag % 2 == 0 { 27 } else { 9 }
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
mod tests;
