use super::*;

pub(in crate::check) const DISPLAY: IfaceId = IfaceId(0);
pub(in crate::check) const EQ: IfaceId = IfaceId(1);
pub(in crate::check) const ORD: IfaceId = IfaceId(2);
pub(in crate::check) const HASH: IfaceId = IfaceId(3);
pub(in crate::check) const ADD: IfaceId = IfaceId(4);
pub(in crate::check) const SUB: IfaceId = IfaceId(5);
pub(in crate::check) const MUL: IfaceId = IfaceId(6);
pub(in crate::check) const DIV: IfaceId = IfaceId(7);
pub(in crate::check) const MOD: IfaceId = IfaceId(8);
pub(in crate::check) const NEG: IfaceId = IfaceId(9);
pub(in crate::check) const CLONE: IfaceId = IfaceId(10);

pub(in crate::check) const INDEX_GENERIC: GenericIfaceId = GenericIfaceId(1);
pub(in crate::check) const INDEX_MUT_GENERIC: GenericIfaceId = GenericIfaceId(2);

pub(in crate::check) const BUILTIN_CONCRETE_IFACE_NAMES: [&str; 11] = [
    "Display", "Eq", "Ord", "Hash", "Add", "Sub", "Mul", "Div", "Mod", "Neg", "Clone",
];

pub(in crate::check) const BUILTIN_GENERIC_IFACE_NAMES: [&str; 3] = ["From", "Index", "IndexMut"];

fn simple_type(name: &str) -> TypeRef {
    TypeRef::simple(name, Span::default())
}

fn param(name: &str, mode: ParamMode, ty: &str) -> Param {
    Param {
        is_variadic: false,
        mode,
        name: name.into(),
        ty: simple_type(ty),
        span: Span::default(),
    }
}

fn sig(
    name: &str,
    self_param: Option<SelfParam>,
    params: Vec<Param>,
    ret: &str,
    body: Option<Block>,
) -> InterfaceMethodSig {
    InterfaceMethodSig {
        name: name.into(),
        generics: Vec::new(),
        self_param,
        params,
        return_type: simple_type(ret),
        body,
        span: Span::default(),
    }
}

fn self_ident() -> Expr {
    Expr {
        kind: ExprKind::Ident("self".into()),
        span: Span::default(),
    }
}

fn other_ident() -> Expr {
    Expr {
        kind: ExprKind::Ident("other".into()),
        span: Span::default(),
    }
}

fn cmp_call() -> Expr {
    Expr {
        kind: ExprKind::MemberCall {
            target: Box::new(self_ident()),
            member: "cmp".into(),
            generics: Vec::new(),
            args: vec![other_ident()],
        },
        span: Span::default(),
    }
}

fn ret_block(expr: Expr) -> Block {
    Block {
        stmts: vec![Stmt::Return {
            value: Some(expr),
            span: Span::default(),
        }],
        span: Span::default(),
    }
}

fn cmp_default_body(op: BinaryOp, trit_raw: &str) -> Block {
    let lit = Expr {
        kind: ExprKind::TritLit {
            raw: trit_raw.into(),
            single_trit: true,
        },
        span: Span::default(),
    };
    ret_block(Expr {
        kind: ExprKind::Binary {
            op,
            lhs: Box::new(cmp_call()),
            rhs: Box::new(lit),
        },
        span: Span::default(),
    })
}

fn eq_ne_default_body() -> Block {
    let eq_call = Expr {
        kind: ExprKind::MemberCall {
            target: Box::new(self_ident()),
            member: "eq".into(),
            generics: Vec::new(),
            args: vec![other_ident()],
        },
        span: Span::default(),
    };
    ret_block(Expr {
        kind: ExprKind::Unary {
            op: UnaryOp::NotBool,
            expr: Box::new(eq_call),
        },
        span: Span::default(),
    })
}

fn simple_iface(
    name: &str,
    supers: Vec<TypeRef>,
    methods: Vec<InterfaceMethodSig>,
) -> InterfaceDecl {
    InterfaceDecl {
        is_pub: true,
        name: name.into(),
        generics: Vec::new(),
        supers,
        methods,
        span: Span::default(),
    }
}

fn binop_iface(name: &str, method: &str) -> InterfaceDecl {
    simple_iface(
        name,
        Vec::new(),
        vec![sig(
            method,
            Some(SelfParam::Val),
            vec![param("rhs", ParamMode::Val, "Self")],
            "Self",
            None,
        )],
    )
}

pub(in crate::check) fn builtin_concrete_ifaces() -> [InterfaceDecl; 11] {
    [
        // 0: Display
        simple_iface(
            "Display",
            Vec::new(),
            vec![sig("fmt", Some(SelfParam::Val), Vec::new(), "string", None)],
        ),
        // 1: Eq
        simple_iface(
            "Eq",
            Vec::new(),
            vec![
                sig(
                    "eq",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "bool",
                    None,
                ),
                sig(
                    "ne",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "bool",
                    Some(eq_ne_default_body()),
                ),
            ],
        ),
        // 2: Ord : Eq
        simple_iface(
            "Ord",
            vec![simple_type("Eq")],
            vec![
                sig(
                    "cmp",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "trit",
                    None,
                ),
                sig(
                    "lt",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "bool",
                    Some(cmp_default_body(BinaryOp::Eq, "-")),
                ),
                sig(
                    "le",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "bool",
                    Some(cmp_default_body(BinaryOp::Ne, "+")),
                ),
                sig(
                    "gt",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "bool",
                    Some(cmp_default_body(BinaryOp::Eq, "+")),
                ),
                sig(
                    "ge",
                    Some(SelfParam::Val),
                    vec![param("other", ParamMode::Val, "Self")],
                    "bool",
                    Some(cmp_default_body(BinaryOp::Ne, "-")),
                ),
            ],
        ),
        // 3: Hash
        simple_iface(
            "Hash",
            Vec::new(),
            vec![sig("hash", Some(SelfParam::Val), Vec::new(), "i27", None)],
        ),
        // 4..=8: Add, Sub, Mul, Div, Mod
        binop_iface("Add", "add"),
        binop_iface("Sub", "sub"),
        binop_iface("Mul", "mul"),
        binop_iface("Div", "div"),
        binop_iface("Mod", "rem"),
        // 9: Neg
        simple_iface(
            "Neg",
            Vec::new(),
            vec![sig("neg", Some(SelfParam::Val), Vec::new(), "Self", None)],
        ),
        // 10: Clone
        simple_iface(
            "Clone",
            Vec::new(),
            vec![sig("clone", Some(SelfParam::Val), Vec::new(), "Self", None)],
        ),
    ]
}

pub(in crate::check) fn builtin_generic_ifaces() -> [InterfaceDecl; 3] {
    let gparam = |name: &str| GenericParam::Type {
        name: name.into(),
        bounds: Vec::new(),
        span: Span::default(),
    };
    [
        // 0: From<T>
        InterfaceDecl {
            is_pub: true,
            name: "From".into(),
            generics: vec![gparam("T")],
            supers: Vec::new(),
            methods: vec![sig(
                "from",
                None,
                vec![param("value", ParamMode::Move, "T")],
                "Self",
                None,
            )],
            span: Span::default(),
        },
        // 1: Index<K, V>
        InterfaceDecl {
            is_pub: true,
            name: "Index".into(),
            generics: vec![gparam("K"), gparam("V")],
            supers: Vec::new(),
            methods: vec![sig(
                "index",
                Some(SelfParam::Val),
                vec![param("key", ParamMode::Val, "K")],
                "V",
                None,
            )],
            span: Span::default(),
        },
        // 2: IndexMut<K, V>
        InterfaceDecl {
            is_pub: true,
            name: "IndexMut".into(),
            generics: vec![gparam("K"), gparam("V")],
            supers: Vec::new(),
            methods: vec![sig(
                "index_set",
                Some(SelfParam::Var),
                vec![
                    param("key", ParamMode::Val, "K"),
                    param("value", ParamMode::Move, "V"),
                ],
                "unit",
                None,
            )],
            span: Span::default(),
        },
    ]
}
