//! Abstract Syntax Tree for Tril v0.1 (P3-A1 scalar subset + frozen grammar shapes).

use crate::span::Span;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub items: Vec<TopItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopItem {
    Func(FuncDecl),
    Binding(BindingStmt),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutability {
    Val,
    Var,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeRef {
    pub name: String,
    pub generics: Vec<TypeRef>,
    pub nullable: bool,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub is_var: bool,
    pub name: String,
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuncDecl {
    pub name: String,
    pub receiver: Option<String>,
    pub params: Vec<Param>,
    pub return_type: TypeRef,
    pub body: Block,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingStmt {
    pub mutability: Mutability,
    pub name: String,
    pub ty: Option<TypeRef>,
    pub init: Option<Expr>,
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
pub enum Stmt {
    Binding(BindingStmt),
    LocalFunc(FuncDecl),
    Assign {
        target: String,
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
pub enum Pattern {
    Wildcard(Span),
    BoolLit {
        value: bool,
        span: Span,
    },
    TritLit {
        value: i8,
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
pub enum ExprKind {
    Ident(String),
    IntLit(String),
    TritLit {
        raw: String,
        single_trit: bool,
    },
    FloatLit(String),
    BoolLit(bool),
    StringLit(String),
    NullLit,
    Call {
        callee: Box<Expr>,
        generics: Vec<TypeRef>,
        args: Vec<Expr>,
    },
    MemberAccess {
        target: Box<Expr>,
        member: String,
    },
    MemberCall {
        target: Box<Expr>,
        member: String,
        generics: Vec<TypeRef>,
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
}
