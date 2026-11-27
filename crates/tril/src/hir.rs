//! Typed High-level IR (HIR) for Tril v0.1 (P3-A2: scalars, composites, methods, patterns).

use btvm::btf::DecodedFloat;

use crate::ast::{BinaryOp, CastKind, UnaryOp};
use crate::span::Span;
use crate::types::{EnumId, StructId, Type, TypeRegistry};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FuncId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct VarId(pub usize);

#[derive(Clone, Debug)]
pub struct TypedProgram {
    pub types: TypeRegistry,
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

/// Addressed storage target for assignments and `var` borrows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedPlace {
    pub root: VarId,
    pub is_global: bool,
    pub offset_trits: u32,
    pub ty: Type,
}

#[derive(Clone, Debug)]
pub enum TypedStmt {
    Assign {
        target: TypedPlace,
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
pub enum TypedPattern {
    Wildcard,
    Trit(i8),
    Bool(bool),
    Int(i64),
    ConstVar {
        id: VarId,
        is_global: bool,
        ty: Type,
    },
    Predicate {
        func: FuncId,
        widen_to: Type,
    },
    EnumVariant {
        enum_id: EnumId,
        variant_idx: usize,
        /// `(payload_field_offset_from_enum_base, local_var_id, field_ty)`
        bindings: Vec<(u32, VarId, Type)>,
    },
}

#[derive(Clone, Debug)]
pub struct TypedMatchArm {
    pub pattern: TypedPattern,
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
    FieldAccess {
        base: Box<TypedExpr>,
        offset_trits: u32,
    },
    StructLit {
        struct_id: StructId,
        fields: Vec<(u32, TypedExpr)>,
    },
    EnumConstruct {
        enum_id: EnumId,
        variant_idx: usize,
        args: Vec<(u32, TypedExpr)>,
    },
    Cmp3 {
        lhs: Box<TypedExpr>,
        rhs: Box<TypedExpr>,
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
