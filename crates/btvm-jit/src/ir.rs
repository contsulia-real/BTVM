//! Plain JIT IR and safe host trait shared between `btvm-jit` and `btvm`.

pub const H: i64 = 3_812_798_742_493;
pub const M: i64 = 7_625_597_484_987;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum JitAddr {
    Abs(i64),
    Fp(i64),
    IndAbs(i64),
    IndFp(i64),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum JitWidth {
    W1 = 1,
    W3 = 3,
    W9 = 9,
    W27 = 27,
}

impl JitWidth {
    #[inline]
    pub const fn trits(self) -> i64 {
        self as i64
    }

    #[inline]
    pub const fn half_bound(self) -> i64 {
        match self {
            Self::W1 => 1,
            Self::W3 => 13,
            Self::W9 => 9_841,
            Self::W27 => H,
        }
    }

    #[inline]
    pub const fn modulus(self) -> i64 {
        match self {
            Self::W1 => 3,
            Self::W3 => 27,
            Self::W9 => 19_683,
            Self::W27 => M,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitUnOp {
    Neg,
    Abs,
    Sign,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitRelOp {
    Cmp,
    Eq,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitTritOp {
    And,
    Or,
    Xor,
}

/// Compact opcode tag for floating-point trampolines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum JitFloatOpCode {
    Fadd = 0,
    Fsub = 1,
    Fmul = 2,
    Fdiv = 3,
    Fneg = 4,
    Fabs = 5,
    Fsqrt = 6,
    Itof = 7,
    Ftoi = 8,
    Fcvt = 9,
    Fclass = 10,
}

#[derive(Clone, Copy, Debug)]
pub enum JitOpKind {
    IntBin1 {
        op: JitBinOp,
        width: JitWidth,
        dst: JitAddr,
        a: JitAddr,
        b: JitAddr,
    },
    IntUn1 {
        op: JitUnOp,
        width: JitWidth,
        dst: JitAddr,
        a: JitAddr,
    },
    Rel1 {
        op: JitRelOp,
        width: JitWidth,
        dst: JitAddr,
        a: JitAddr,
        b: JitAddr,
    },
    Fill1 {
        width: JitWidth,
        dst: JitAddr,
        imm: i64,
    },
    CopySmall {
        dst: JitAddr,
        src: JitAddr,
        len: u8,
    },
    Not1 {
        dst: JitAddr,
        src: JitAddr,
    },
    TritBin1 {
        op: JitTritOp,
        dst: JitAddr,
        a: JitAddr,
        b: JitAddr,
    },
    FloatOp {
        op: JitFloatOpCode,
        fmt_a: u8,
        fmt_b: u8,
        dst: JitAddr,
        a: JitAddr,
        b: Option<JitAddr>,
    },
    Fcmp1 {
        fmt: u8,
        rel: JitAddr,
        ord: JitAddr,
        a: JitAddr,
        b: JitAddr,
    },
    GetFp {
        dst: JitAddr,
    },
    SetFp {
        frame: JitAddr,
    },
    Jmp {
        target: JitAddr,
    },
    Jal {
        dst: JitAddr,
        target: JitAddr,
    },
    Br3 {
        cond: JitAddr,
        targets: [JitAddr; 3],
    },
    Brs {
        width: JitWidth,
        cond: JitAddr,
        targets: [JitAddr; 3],
    },
    BrCmp {
        width: JitWidth,
        a: JitAddr,
        b: JitAddr,
        targets: [JitAddr; 3],
    },
    Nop,
    Halt,
    Fallback,
}

#[derive(Clone, Copy, Debug)]
pub struct JitOp {
    pub pc: i64,
    pub next_pc: i64,
    pub kind: JitOpKind,
}

#[derive(Clone, Debug)]
pub struct JitBlock {
    pub entry_pc: i64,
    pub ops: Vec<JitOp>,
}

#[derive(Clone, Debug)]
pub struct JitRegion {
    pub entry_pc: i64,
    pub epoch: u64,
    pub blocks: Vec<JitBlock>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum JitTier {
    Baseline = 1,
    Optimized = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum JitExitKind {
    Halt = 0,
    Branch = 1,
    Fallback = 2,
    StepBudget = 3,
}

impl JitExitKind {
    #[inline]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Halt,
            1 => Self::Branch,
            2 => Self::Fallback,
            _ => Self::StepBudget,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JitRunResult {
    pub kind: JitExitKind,
    pub exit_pc: i64,
    pub fp: i64,
    pub steps: u64,
}

/// Safe memory/BTF runtime interface invoked by compiled JIT regions.
pub trait JitHost {
    fn check_region_rw(&mut self, start: i64, len: i64, write: bool) -> bool;
    fn read_checked(&mut self, addr: i64, width: u8, ok: &mut bool) -> i64;
    fn write_checked(&mut self, addr: i64, width: u8, val: i64) -> bool;
    fn read_unchecked(&mut self, addr: i64, width: u8) -> i64;
    fn write_unchecked(&mut self, addr: i64, width: u8, val: i64);
    fn copy_small_checked(&mut self, dst: i64, src: i64, len: u8) -> bool;
    #[allow(clippy::too_many_arguments)]
    fn float_op(
        &mut self,
        op: u8,
        fmt_a: u8,
        fmt_b: u8,
        dst: i64,
        a: i64,
        b: i64,
        has_b: bool,
    ) -> bool;
    fn fcmp_op(&mut self, fmt: u8, rel: i64, ord: i64, a: i64, b: i64) -> bool;
}
