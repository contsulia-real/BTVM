//! Abstract Syntax Tree for Tril v0.1 (P3-A4: modules, visibility, ownership, pointers, asm).

use crate::span::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub items: Vec<TopItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopItem {
    Use(UseDecl),
    Func(FuncDecl),
    Binding(BindingStmt),
    Struct(StructDecl),
    Enum(EnumDecl),
    Interface(InterfaceDecl),
    Extend(ExtendDecl),
    TypeAlias(TypeAliasDecl),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeAliasDecl {
    pub is_pub: bool,
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub target: TypeRef,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseGroupItem {
    pub name: String,
    pub alias: Option<String>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UseKind {
    Path { alias: Option<String> },
    Group(Vec<UseGroupItem>),
    Glob,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseDecl {
    pub is_pub: bool,
    pub path: Vec<String>,
    pub kind: UseKind,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutability {
    Val,
    Var,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParamMode {
    Val,
    Var,
    Move,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenericParam {
    Type {
        name: String,
        bounds: Vec<TypeRef>,
        span: Span,
    },
    Const {
        name: String,
        ty: Option<TypeRef>,
        span: Span,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstLenExpr {
    Literal(u32),
    Param(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeArg {
    Type(TypeRef),
    ConstInt(u32, Span),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuncTypeRef {
    pub params: Vec<(ParamMode, TypeRef)>,
    pub ret: TypeRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeRef {
    pub is_var: bool,
    pub path: Vec<String>,
    pub generics: Vec<TypeArg>,
    pub nullable: bool,
    pub span: Span,
    pub tuple_elems: Option<Vec<TypeRef>>,
    pub func_sig: Option<Box<FuncTypeRef>>,
}

impl TypeRef {
    pub fn named(path: Vec<String>, generics: Vec<TypeArg>, span: Span) -> Self {
        Self {
            is_var: false,
            path,
            generics,
            nullable: false,
            span,
            tuple_elems: None,
            func_sig: None,
        }
    }

    pub fn simple(name: impl Into<String>, span: Span) -> Self {
        Self::named(vec![name.into()], Vec::new(), span)
    }

    pub fn single_name(&self) -> Option<&str> {
        if self.tuple_elems.is_none() && self.func_sig.is_none() && self.path.len() == 1 {
            Some(self.path[0].as_str())
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub is_variadic: bool,
    pub mode: ParamMode,
    pub name: String,
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelfParam {
    Val,
    Var,
    Move,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DynaDepRef {
    pub name: String,
    pub version_req: String,
    pub preferred_hash: btvm::pkg_meta::ContentHash,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternLink {
    pub dyna_dep: Option<DynaDepRef>,
    pub symbol: String,
    pub abi_fingerprint: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuncDecl {
    pub is_pub: bool,
    pub generics: Vec<GenericParam>,
    pub self_param: Option<SelfParam>,
    pub name: String,
    pub receiver: Option<TypeRef>,
    pub params: Vec<Param>,
    pub return_type: TypeRef,
    pub body: Block,
    pub extern_link: Option<ExternLink>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDecl {
    pub is_pub: bool,
    pub mutability: Mutability,
    pub name: String,
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructDecl {
    pub is_pub: bool,
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub implements: Vec<TypeRef>,
    pub fields: Vec<FieldDecl>,
    pub methods: Vec<FuncDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumVariantDecl {
    pub name: String,
    pub fields: Vec<FieldDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumDecl {
    pub is_pub: bool,
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub implements: Vec<TypeRef>,
    pub variants: Vec<EnumVariantDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterfaceMethodSig {
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub self_param: Option<SelfParam>,
    pub params: Vec<Param>,
    pub return_type: TypeRef,
    pub body: Option<Block>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterfaceDecl {
    pub is_pub: bool,
    pub name: String,
    pub generics: Vec<GenericParam>,
    pub supers: Vec<TypeRef>,
    pub methods: Vec<InterfaceMethodSig>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtendDecl {
    pub is_pub: bool,
    pub generics: Vec<GenericParam>,
    pub target: TypeRef,
    pub iface: TypeRef,
    pub methods: Vec<FuncDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingStmt {
    pub is_pub: bool,
    pub mutability: Mutability,
    pub name: String,
    pub ty: Option<TypeRef>,
    pub init: Option<Expr>,
    pub extern_link: Option<ExternLink>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsmBlock {
    pub raw: String,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    ModAssign,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignStep {
    Field(String, Span),
    Index(Box<Expr>, Span),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignRoot {
    Ident(String),
    Deref(Box<Expr>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssignTarget {
    pub root: AssignRoot,
    pub steps: Vec<AssignStep>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stmt {
    For {
        is_var: bool,
        var_name: String,
        tuple_names: Vec<Option<String>>,
        iter: Expr,
        body: Block,
        span: Span,
    },
    Binding(BindingStmt),
    TupleDestruct {
        mutability: Mutability,
        names: Vec<Option<String>>,
        init: Expr,
        span: Span,
    },
    LocalFunc(FuncDecl),
    Assign {
        target: AssignTarget,
        op: AssignOp,
        value: Expr,
        span: Span,
    },
    If {
        cond: Expr,
        then_block: Block,
        else_branch: Option<ElseBranch>,
        span: Span,
    },
    While {
        cond: Expr,
        body: Block,
        span: Span,
    },
    Loop {
        body: Block,
        span: Span,
    },
    Unsafe {
        body: Block,
        span: Span,
    },
    Asm(AsmBlock),
    Match(MatchNode),
    Break(Span),
    Continue(Span),
    Return {
        value: Option<Expr>,
        span: Span,
    },
    Expr {
        expr: Expr,
        span: Span,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElseBranch {
    ElseIf(Box<Stmt>),
    Block(Block),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchNode {
    pub scrutinee: Expr,
    pub arms: Vec<MatchArm>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body: MatchBody,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatternBinding {
    Wildcard(Span),
    Ident(String, Span),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pattern {
    Wildcard(Span),
    BoolLit {
        value: bool,
        span: Span,
    },
    TritLit {
        raw: String,
        single_trit: bool,
        span: Span,
    },
    IntLit {
        negative: bool,
        raw: String,
        span: Span,
    },
    Name {
        name: String,
        span: Span,
    },
    Path {
        path: Vec<String>,
        generics: Vec<TypeArg>,
        bindings: Vec<PatternBinding>,
        has_parens: bool,
        span: Span,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatchBody {
    Expr(Expr),
    Block(Block),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    NotBool,
    NotTrit,
    Deref,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    TritAnd,
    TritXor,
    TritOr,
    BoolAnd,
    BoolOr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastKind {
    As,
    To,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StringInterpPart {
    Literal(String, Span),
    Expr(Expr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosureParam {
    pub mode: ParamMode,
    pub name: String,
    pub ty: Option<TypeRef>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClosureBody {
    Expr(Box<Expr>),
    Block(Block),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExprKind {
    Spread(Box<Expr>),
    Try(Box<Expr>),
    GenericInst {
        target: Box<Expr>,
        generics: Vec<TypeArg>,
    },
    Ident(String),
    IntLit(String),
    TritLit {
        raw: String,
        single_trit: bool,
    },
    FloatLit(String),
    BoolLit(bool),
    StringLit(String),
    StringInterp(Vec<StringInterpPart>),
    NullLit,
    StructLit {
        type_path: Vec<String>,
        generics: Vec<TypeArg>,
        fields: Vec<(String, Expr, Span)>,
    },
    Move(Box<Expr>),
    UnsafeBlock(Block),
    VecLit(Vec<Expr>),
    TupleLit(Vec<Expr>),
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        inclusive: bool,
    },
    VecRepeat {
        value: Box<Expr>,
        len: ConstLenExpr,
        len_span: Span,
    },
    Call {
        callee: Box<Expr>,
        generics: Vec<TypeArg>,
        args: Vec<Expr>,
    },
    MemberAccess {
        target: Box<Expr>,
        member: String,
    },
    MemberCall {
        target: Box<Expr>,
        member: String,
        generics: Vec<TypeArg>,
        args: Vec<Expr>,
    },
    Index {
        target: Box<Expr>,
        index: Box<Expr>,
    },
    PrefixCall {
        callee: String,
        arg: Box<Expr>,
    },
    InfixCall {
        lhs: Box<Expr>,
        method: String,
        rhs: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Cast {
        kind: CastKind,
        expr: Box<Expr>,
        target: TypeRef,
    },
    IfExpr {
        cond: Box<Expr>,
        then_block: Block,
        else_block: Block,
    },
    Match(Box<MatchNode>),
    Closure {
        params: Vec<ClosureParam>,
        return_type: Option<TypeRef>,
        body: ClosureBody,
    },
}
