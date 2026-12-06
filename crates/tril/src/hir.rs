//! Typed High-level IR (HIR) for Tril v0.1 (P3-A4a: ownership, move/drop, pointers, unsafe/asm).

use btvm::btf::DecodedFloat;

use crate::ast::{BinaryOp, CastKind, UnaryOp};
use crate::span::Span;
use crate::types::{
    EnumId, FuncTypeId, IfaceId, ListId, SliceId, StructId, Type, TypeRegistry, VecId, VtableId,
};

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
    pub is_lib: bool,
}

#[derive(Clone, Debug)]
pub struct TypedGlobal {
    pub id: VarId,
    pub name: String,
    pub ty: Type,
    pub is_var: bool,
    pub init: Option<TypedExpr>,
    pub extern_link: Option<crate::ast::ExternLink>,
    pub mod_id: Option<crate::module::ModuleId>,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct TypedVar {
    pub id: VarId,
    pub name: String,
    pub ty: Type,
    pub is_var: bool,
    pub is_param: bool,
    pub is_move_param: bool,
    pub is_borrowed_ptr: bool,
}

#[derive(Clone, Debug)]
pub struct TypedFunc {
    pub id: FuncId,
    pub symbol: String,
    pub params: Vec<VarId>,
    pub return_type: Type,
    pub locals: Vec<TypedVar>,
    pub body: TypedBlock,
    pub extern_link: Option<crate::ast::ExternLink>,
    pub mod_id: Option<crate::module::ModuleId>,
    pub span: Span,
    pub source_file: Option<String>,
    pub closure_captures: Vec<(VarId, u32)>,
}

#[derive(Clone, Debug)]
pub struct TypedBlock {
    pub owned_locals: Vec<VarId>,
    pub stmts: Vec<TypedStmt>,
}

/// Storage projection step from a root variable, global, or dereferenced pointer.
#[derive(Clone, Debug)]
pub enum TypedPlaceStep {
    StaticOffset(u32),
    DynamicIndex {
        index: Box<TypedExpr>,
        len: u32,
        elem_width_trits: u32,
    },
    ListDynamicIndex {
        index: Box<TypedExpr>,
        elem_width_trits: u32,
    },
}

#[derive(Clone, Debug)]
pub enum TypedPlaceRoot {
    Var { id: VarId, is_global: bool },
    Deref(Box<TypedExpr>),
}

/// Addressed storage target for assignments and `var` / `ptr_of` borrows.
#[derive(Clone, Debug)]
pub struct TypedPlace {
    pub root: TypedPlaceRoot,
    pub steps: Vec<TypedPlaceStep>,
    pub ty: Type,
}

#[derive(Clone, Debug)]
pub enum TypedAsmPart {
    Raw(String),
    Slot {
        root: VarId,
        is_global: bool,
        field_offset: i64,
        double_deref: bool,
        extra_trit_offset: i64,
    },
}

#[derive(Clone, Debug)]
pub enum TypedStmt {
    Assign {
        target: TypedPlace,
        value: TypedExpr,
    },
    CompoundAssign {
        target: TypedPlace,
        op: BinaryOp,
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
    For {
        var_id: VarId,
        is_var: bool,
        iter: TypedExpr,
        tuple_bindings: Vec<(u32, VarId)>,
        body: TypedBlock,
    },
    TupleDestruct {
        init: TypedExpr,
        bindings: Vec<Option<VarId>>,
    },
    Unsafe(TypedBlock),
    Asm {
        parts: Vec<TypedAsmPart>,
    },
    Match {
        scrutinee: TypedExpr,
        consumes_scrutinee: bool,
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
        /// `(payload_field_offset_from_enum_base, local_var_id, field_ty, is_unbound_wildcard)`
        bindings: Vec<(u32, Option<VarId>, Type)>,
    },
}

#[derive(Clone, Debug)]
pub struct TypedMatchArm {
    pub pattern: TypedPattern,
    pub pattern_owned_locals: Vec<VarId>,
    pub body: TypedBlock,
    pub result: Option<TypedExpr>,
}

#[derive(Clone, Debug)]
pub struct TypedExpr {
    pub kind: TypedExprKind,
    pub ty: Type,
    pub span: Span,
}

#[derive(Clone, Copy, Debug)]
pub enum StringOp {
    Len,
    Cap,
    IsEmpty,
    DataAddr,
    ByteAt,
    Concat,
    Clone,
    FromRawParts,
    Format,
    Eq,
    Ne,
    Cmp,
    Hash,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ListOp {
    New,
    WithCapacity,
    Len,
    Cap,
    IsEmpty,
    DataAddr,
    Push,
    TryPush,
    Pop,
    Clear,
    Sum,
    Insert,
    Remove,
    Swap,
    Reserve,
    Clone,
    ExtendMove,
    ExtendCopy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeOp {
    Contains,
    IsEmpty,
    Len,
}

#[derive(Clone, Debug)]
pub struct AssertEqCheck {
    pub lhs: Box<TypedExpr>,
    pub rhs: Box<TypedExpr>,
    pub cmp_func: Option<FuncId>,
    pub display_func: Option<FuncId>,
    pub prefix: String,
    pub msg: Option<Box<TypedExpr>>,
    pub trap_code: i64,
}

#[derive(Clone, Debug)]
pub enum TypedExprKind {
    MakeSlice {
        elems: Vec<TypedExpr>,
        slice_id: SliceId,
    },
    SpreadSlice {
        source: Box<TypedExpr>,
        slice_id: SliceId,
    },
    SliceLen {
        slice: Box<TypedExpr>,
    },
    SliceIndex {
        slice: Box<TypedExpr>,
        index: Box<TypedExpr>,
        elem_width_trits: u32,
    },
    Try {
        expr: Box<TypedExpr>,
        result_enum: EnumId,
        ok_ty: Type,
        err_ty: Type,
        convert_err: Option<FuncId>,
    },
    StringLit(Vec<u8>),
    StringOp {
        op: StringOp,
        args: Vec<TypedExpr>,
    },
    ListOp {
        op: ListOp,
        list_id: ListId,
        args: Vec<TypedExpr>,
    },
    RangeOp {
        op: RangeOp,
        inclusive: bool,
        args: Vec<TypedExpr>,
    },
    ListIndex {
        target: Box<TypedExpr>,
        index: Box<TypedExpr>,
        elem_width_trits: u32,
    },
    IntConst(i64),
    TritConst(i8),
    BoolConst(bool),
    FloatConst(DecodedFloat),
    NullPtr,
    Var {
        id: VarId,
        is_global: bool,
    },
    Move {
        id: VarId,
    },
    Deref {
        ptr: Box<TypedExpr>,
    },
    PtrOf {
        place: TypedPlace,
    },
    PtrOffset {
        ptr: Box<TypedExpr>,
        count: Box<TypedExpr>,
        elem_width_trits: u32,
    },
    PtrAddr {
        ptr: Box<TypedExpr>,
    },
    PtrIsNull {
        ptr: Box<TypedExpr>,
    },
    UnsafeBlock {
        block: TypedBlock,
        val: Option<Box<TypedExpr>>,
    },
    FieldAccess {
        base: Box<TypedExpr>,
        field_idx: usize,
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
    VecLit {
        vec_id: VecId,
        elems: Vec<TypedExpr>,
    },
    VecRepeat {
        vec_id: VecId,
        value: Box<TypedExpr>,
        len: u32,
    },
    Index {
        target: Box<TypedExpr>,
        index: Box<TypedExpr>,
        len: u32,
        elem_width_trits: u32,
        const_index: Option<u32>,
    },
    VecSum {
        vec: Box<TypedExpr>,
        vec_id: VecId,
    },
    VecLen {
        vec: Box<TypedExpr>,
        len: u32,
    },
    VecDot {
        lhs: Box<TypedExpr>,
        rhs: Box<TypedExpr>,
        vec_id: VecId,
    },
    VecTDot {
        lhs: Box<TypedExpr>,
        rhs: Box<TypedExpr>,
        int_vec_id: VecId,
        int_is_lhs: bool,
    },
    VecSelect3 {
        mask: Box<TypedExpr>,
        neg: Box<TypedExpr>,
        zero: Box<TypedExpr>,
        pos: Box<TypedExpr>,
        vec_id: VecId,
    },
    Cmp3 {
        lhs: Box<TypedExpr>,
        rhs: Box<TypedExpr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<TypedExpr>,
    },
    RawHash(Box<TypedExpr>),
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
    MakeIfaceView {
        expr: Box<TypedExpr>,
        vtable_id: VtableId,
        is_var: bool,
    },
    IfaceCall {
        receiver: Box<TypedExpr>,
        iface_id: IfaceId,
        method_idx: usize,
        args: Vec<TypedExpr>,
    },
    MakeClosure {
        func: FuncId,
        env: Option<Box<TypedExpr>>,
        captures: Vec<(TypedPlace, bool)>,
        is_var: bool,
    },
    ClosureCall {
        callee: Box<TypedExpr>,
        func_ty: FuncTypeId,
        args: Vec<TypedExpr>,
    },
    Panic {
        msg: Box<TypedExpr>,
        trap_code: i64,
    },
    Assert {
        cond: Box<TypedExpr>,
        fail_msg: Box<TypedExpr>,
        trap_code: i64,
    },
    AssertEq(AssertEqCheck),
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
        consumes_scrutinee: bool,
        arms: Vec<TypedMatchArm>,
    },
}
