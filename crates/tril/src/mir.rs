//! Place-based TCIM-MIR for Tril v0.1 (§7, P3-A1 scalar subset).

use std::fmt;

use btvm::btf::DecodedFloat;

use crate::ast::{BinaryOp, UnaryOp};
use crate::hir::FuncId;
use crate::types::Type;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlockId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LocalId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PlaceRoot {
    Local(LocalId),
    Param(usize),
    ReturnSlot,
    Global(usize),
}

/// Memory location in BTVM's TCIM storage model (projection-ready for P3-A2/A3).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Place {
    pub root: PlaceRoot,
    pub ty: Type,
}

impl Place {
    pub const fn local(id: LocalId, ty: Type) -> Self {
        Self {
            root: PlaceRoot::Local(id),
            ty,
        }
    }

    pub const fn param(idx: usize, ty: Type) -> Self {
        Self {
            root: PlaceRoot::Param(idx),
            ty,
        }
    }

    pub const fn return_slot(ty: Type) -> Self {
        Self {
            root: PlaceRoot::ReturnSlot,
            ty,
        }
    }

    pub const fn global(idx: usize, ty: Type) -> Self {
        Self {
            root: PlaceRoot::Global(idx),
            ty,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MirProgram {
    pub globals: Vec<MirGlobal>,
    pub funcs: Vec<MirFunc>,
    pub main_id: FuncId,
}

#[derive(Clone, Debug)]
pub struct MirGlobal {
    pub name: String,
    pub ty: Type,
}

#[derive(Clone, Debug)]
pub struct MirLocal {
    pub id: LocalId,
    pub name: String,
    pub ty: Type,
    /// Negative offset magnitude from FP (slot occupies `[FP - fp_neg_offset .. FP - fp_neg_offset + width)`).
    pub fp_neg_offset: i64,
}

#[derive(Clone, Debug)]
pub struct MirFunc {
    pub id: FuncId,
    pub symbol: String,
    pub params: Vec<(Type, i64)>, // (type, positive FP offset >= 54 + ret_width)
    pub return_type: Type,
    pub io_size: i64,
    pub locals: Vec<MirLocal>,
    pub locals_trits: i64,
    pub blocks: Vec<BasicBlock>,
}

#[derive(Clone, Debug)]
pub struct BasicBlock {
    pub id: BlockId,
    pub stmts: Vec<MirStmt>,
    pub term: MirTerm,
}

#[derive(Clone, Debug)]
pub enum MirStmt {
    ConstInt {
        dst: Place,
        value: i64,
    },
    ConstTrit {
        dst: Place,
        value: i8,
    },
    ConstBool {
        dst: Place,
        value: bool,
    },
    ConstFloat {
        dst: Place,
        value: DecodedFloat,
    },
    Copy {
        dst: Place,
        src: Place,
    },
    WidenInt {
        dst: Place,
        src: Place,
    },
    NarrowInt {
        dst: Place,
        src: Place,
    },
    IntToFloat {
        dst: Place,
        src: Place,
    },
    FloatToInt {
        dst: Place,
        src: Place,
    },
    FloatCvt {
        dst: Place,
        src: Place,
    },
    BoolToTrit {
        dst: Place,
        src: Place,
    },
    Unary {
        dst: Place,
        op: UnaryOp,
        src: Place,
    },
    Binary {
        dst: Place,
        op: BinaryOp,
        lhs: Place,
        rhs: Place,
    },
    Call {
        dst: Option<Place>,
        func: FuncId,
        args: Vec<Place>,
    },
}

#[derive(Clone, Debug)]
pub enum MirTerm {
    Goto(BlockId),
    BranchBool {
        cond: Place,
        true_bb: BlockId,
        false_bb: BlockId,
    },
    BranchTrit {
        scrutinee: Place,
        neg_bb: BlockId,
        zero_bb: BlockId,
        pos_bb: BlockId,
    },
    Return,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.root {
            PlaceRoot::Local(id) => write!(f, "_l{}:{}", id.0, self.ty.name()),
            PlaceRoot::Param(i) => write!(f, "_p{i}:{}", self.ty.name()),
            PlaceRoot::ReturnSlot => write!(f, "_ret:{}", self.ty.name()),
            PlaceRoot::Global(i) => write!(f, "_g{i}:{}", self.ty.name()),
        }
    }
}

impl fmt::Display for MirProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, g) in self.globals.iter().enumerate() {
            writeln!(f, "global _g{i} ({}): {}", g.name, g.ty.name())?;
        }
        for func in &self.funcs {
            writeln!(
                f,
                "func {} (io={}T, locals={}T) -> {} {{",
                func.symbol,
                func.io_size,
                func.locals_trits,
                func.return_type.name()
            )?;
            for bb in &func.blocks {
                writeln!(f, "  bb{}:", bb.id.0)?;
                for stmt in &bb.stmts {
                    writeln!(f, "    {stmt:?}")?;
                }
                writeln!(f, "    {:?}", bb.term)?;
            }
            writeln!(f, "}}")?;
        }
        Ok(())
    }
}
