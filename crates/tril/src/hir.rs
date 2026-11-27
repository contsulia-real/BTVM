//! Typed High-level IR (HIR) for Tril v0.1 (P3-A1 scalar subset).

use btvm::btf::DecodedFloat;

use crate::ast::{BinaryOp, CastKind, UnaryOp};
use crate::span::Span;
use crate::types::Type;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FuncId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct VarId(pub usize);

#[derive(Clone, Debug)]
pub struct TypedProgram {
    pub globals: Vec<TypedGlobal>,
    pub funcs: Vec<TypedFunc>,
    pub main_id: FuncId,
}

#[derive(Clone, Debug)]
pub struct TypedGlobal {
    pub id: VarId,
    pub name: String,
    pub ty: Type,
    pub is_var: bool,
    pub init: Option<TypedExpr>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypedVar {
    pub id: VarId,
    pub name: String,
    pub ty: Type,
    pub is_var: bool,
    pub is_param: bool,
}

#[derive(Clone, Debug)]
pub struct TypedFunc {
    pub id: FuncId,
    pub symbol: String,
    pub params: Vec<VarId>,
    pub return_type: Type,
    pub locals: Vec<TypedVar>,
    pub body: TypedBlock,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypedBlock {
    pub stmts: Vec<TypedStmt>,
}

#[derive(Clone, Debug)]
pub enum TypedStmt {
    Assign {
        target: VarId,
        is_global: bool,
        value: TypedExpr,
    },
    If {
        cond: TypedExpr,
        then_block: TypedBlock,
        else_block: Option<TypedBlock>,
    },
    While {
        cond: TypedExpr,
        body: TypedBlock,
    },
    Loop {
        body: TypedBlock,
    },
    Match {
        scrutinee: TypedExpr,
        arms: Vec<TypedMatchArm>,
    },
    Break,
    Continue,
    Return {
        value: Option<TypedExpr>,
    },
    Expr(TypedExpr),
}

#[derive(Clone, Debug)]
pub struct TypedMatchArm {
    /// None = wildcard `_`
    pub pattern: Option<i8>,
    pub body: TypedBlock,
    pub result: Option<TypedExpr>,
}

#[derive(Clone, Debug)]
pub struct TypedExpr {
    pub kind: TypedExprKind,
    pub ty: Type,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub enum TypedExprKind {
    IntConst(i64),
    TritConst(i8),
    BoolConst(bool),
    FloatConst(DecodedFloat),
    Var {
        id: VarId,
        is_global: bool,
    },
    Unary {
        op: UnaryOp,
        expr: Box<TypedExpr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<TypedExpr>,
        rhs: Box<TypedExpr>,
    },
    Cast {
        kind: CastKind,
        expr: Box<TypedExpr>,
        from_ty: Type,
    },
    Call {
        func: FuncId,
        args: Vec<TypedExpr>,
    },
    IfExpr {
        cond: Box<TypedExpr>,
        then_block: TypedBlock,
        then_val: Box<TypedExpr>,
        else_block: TypedBlock,
        else_val: Box<TypedExpr>,
    },
    MatchExpr {
        scrutinee: Box<TypedExpr>,
        arms: Vec<TypedMatchArm>,
    },
}
