//! Tril AST/HIR signature pretty-printing, doc comments, and built-in language docs.

use tril::ast::{
    BindingStmt, EnumDecl, FuncDecl, GenericParam, InterfaceDecl, InterfaceMethodSig, Mutability,
    ParamMode, SelfParam, StructDecl, TypeAliasDecl, TypeArg, TypeRef,
};
use tril::span::Span;
use tril::types::{Type, TypeRegistry};

/// Built-in Tril `std.*` submodules available in every project.
pub const STD_MODULES: &[(&str, &str)] = &[
    (
        "algo",
        "Generic sorting, binary search, and slice/list algorithms",
    ),
    (
        "cmp",
        "Ordering (`Ordering`), `Eq`, `Ord`, `min`/`max`/`clamp`",
    ),
    (
        "collections",
        "Generic `Deque<T>`, `MinHeap<T>`, `Map<K, V>`, `Set<K>`, `StringBuilder`",
    ),
    (
        "dyna",
        "Dynamic `.dyna` shared library loading and symbol lookup",
    ),
    ("env", "CLI arguments (`args`) and environment helpers"),
    ("fs", "Sandboxed capability-based file & directory I/O"),
    (
        "http",
        "Pure Tril HTTP/1.1 & HTTPS client, Keep-Alive session, redirects, and server",
    ),
    (
        "io",
        "Dual-mode byte/trit streams, buffered readers/writers, stdin/stdout",
    ),
    ("json", "JSON parser, `JsonValue` DOM, and stringifier"),
    (
        "math",
        "Balanced ternary & BTF mathematical functions (`Float27`/`Float54`)",
    ),
    (
        "net",
        "TCP, TLS, UDP, polling, and DNS primitives with RAII socket handles",
    ),
    (
        "ops",
        "Core operator interfaces (`Add`, `Sub`, `Mul`, `Div`, `Clone`, `Hash`)",
    ),
    (
        "option",
        "Optional value `Option<T>` (`Some`, `None`) and combinators",
    ),
    (
        "parallel",
        "Hardware-thread task spawning (`spawn`, `scope`, `Atom<T>`, `Mutex<T>`, `parallel_for`)",
    ),
    (
        "quic",
        "QUIC v1 (TLS 1.3 over UDP) client, server, multiplexed streams, and RFC 9221 datagrams",
    ),
    (
        "rand",
        "Deterministic and host-seeded pseudo-random number generators",
    ),
    (
        "str",
        "UTF-8 string utilities, splitting, trimming, and parsing",
    ),
    ("sys", "Low-level BTVM system calls and clock helpers"),
    ("test", "Unit testing assertions and reporting helpers"),
    ("time", "Host clock timestamps and elapsed duration helpers"),
    (
        "url",
        "URL parser/resolver, percent-encoding, and query parameter utilities",
    ),
    (
        "ws",
        "Pure Tril RFC 6455 WebSocket (`ws://` & `wss://`) client and server",
    ),
];

pub struct BuiltinCompletion {
    pub label: &'static str,
    pub kind: u32,
    pub detail: &'static str,
    pub insert_text: Option<&'static str>,
}

pub const BUILTIN_TYPES: &[BuiltinCompletion] = &[
    BuiltinCompletion {
        label: "trit",
        kind: 25,
        detail: "Single balanced ternary digit {-1, 0, +1}",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "bool",
        kind: 25,
        detail: "Boolean value (true / false)",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "i3",
        kind: 25,
        detail: "3-trit signed integer (-13..=13)",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "i9",
        kind: 25,
        detail: "9-trit signed integer (-9841..=9841)",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "i27",
        kind: 25,
        detail: "27-trit primary BTVM word integer",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "f27",
        kind: 25,
        detail: "27-trit Balanced Ternary Float (BTF27)",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "f54",
        kind: 25,
        detail: "54-trit Balanced Ternary Float (BTF54)",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "unit",
        kind: 25,
        detail: "Zero-width unit type",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "str",
        kind: 25,
        detail: "Owned UTF-8 string",
        insert_text: None,
    },
    BuiltinCompletion {
        label: "vec",
        kind: 25,
        detail: "Fixed-length SIMD/GPU vector vec<T, N>",
        insert_text: Some("vec<${1:i27}, ${2:4}>"),
    },
    BuiltinCompletion {
        label: "list",
        kind: 25,
        detail: "Growable heap list<T>",
        insert_text: Some("list<${1:T}>"),
    },
    BuiltinCompletion {
        label: "slice",
        kind: 25,
        detail: "Borrowed contiguous view slice<T>",
        insert_text: Some("slice<${1:T}>"),
    },
    BuiltinCompletion {
        label: "ptr",
        kind: 25,
        detail: "Typed pointer ptr<T> or var ptr<T>",
        insert_text: Some("ptr<${1:T}>"),
    },
    BuiltinCompletion {
        label: "Result",
        kind: 13,
        detail: "Result<T, E> fallible return enum (Ok / Err)",
        insert_text: Some("Result<${1:T}, ${2:Error}>"),
    },
    BuiltinCompletion {
        label: "Option",
        kind: 13,
        detail: "Option<T> optional enum (Some / None)",
        insert_text: Some("Option<${1:T}>"),
    },
    BuiltinCompletion {
        label: "Error",
        kind: 22,
        detail: "Standard Tril error record",
        insert_text: None,
    },
];

pub const BUILTIN_KEYWORDS: &[&str] = &[
    "val",
    "var",
    "func",
    "struct",
    "enum",
    "interface",
    "extend",
    "type",
    "use",
    "pub",
    "const",
    "match",
    "if",
    "else",
    "while",
    "for",
    "in",
    "loop",
    "break",
    "continue",
    "return",
    "move",
    "unsafe",
    "asm",
    "true",
    "false",
    "null",
    "add",
    "sub",
    "mul",
    "div",
    "mod",
    "and",
    "or",
    "not",
    "xor",
    "is",
    "is_not",
    "as",
    "to",
];

/// Common methods for built-in container / value types surfaced in member completion.
pub fn builtin_methods_for_type(ty_hint: Option<&str>) -> &'static [(&'static str, &'static str)] {
    let base = ty_hint.unwrap_or("");
    if base.starts_with("list<") {
        &[
            ("len", "func len(self) -> i27"),
            ("cap", "func cap(self) -> i27"),
            ("is_empty", "func is_empty(self) -> bool"),
            ("push", "func push(var self, val elem)"),
            ("try_push", "func try_push(var self, val elem) -> bool"),
            ("pop", "func pop(var self) -> Option<T>"),
            ("clear", "func clear(var self)"),
            ("insert", "func insert(var self, index: i27, val elem)"),
            ("remove", "func remove(var self, index: i27) -> T"),
            ("swap", "func swap(var self, a: i27, b: i27)"),
            ("reserve", "func reserve(var self, additional: i27)"),
            ("extend", "func extend(var self, other)"),
            ("clone", "func clone(self) -> list<T>"),
        ]
    } else if base.starts_with("slice<") {
        &[
            ("len", "func len(self) -> i27"),
            ("is_empty", "func is_empty(self) -> bool"),
        ]
    } else if base == "str" {
        &[
            ("len", "func len(self) -> i27"),
            ("cap", "func cap(self) -> i27"),
            ("is_empty", "func is_empty(self) -> bool"),
            ("byte_at", "func byte_at(self, idx: i27) -> i9"),
            ("clone", "func clone(self) -> str"),
        ]
    } else if base.starts_with("vec<") {
        &[
            ("len", "func len(self) -> i27"),
            ("sum", "func sum(self) -> T"),
            ("dot", "func dot(self, rhs: vec<T, N>) -> T"),
            ("tdot", "func tdot(self, weights: vec<trit, N>) -> T"),
        ]
    } else if base.starts_with("Range<") || base.starts_with("RangeInclusive<") {
        &[
            ("len", "func len(self) -> i27"),
            ("is_empty", "func is_empty(self) -> bool"),
            ("contains", "func contains(self, value: T) -> bool"),
        ]
    } else {
        &[]
    }
}

pub fn extract_leading_doc_comment(source: &str, def_span: Span) -> Option<String> {
    if def_span.line <= 1 {
        return None;
    }
    let lines: Vec<&str> = source.lines().collect();
    let mut idx = def_span.line.saturating_sub(2);
    let mut collected = Vec::new();
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if let Some(rest) = trimmed.strip_prefix("///") {
            collected.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if let Some(rest) = trimmed.strip_prefix("//") {
            collected.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else {
            break;
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }
    if collected.is_empty() {
        None
    } else {
        collected.reverse();
        Some(collected.join("\n"))
    }
}

pub fn format_generics(generics: &[GenericParam]) -> String {
    if generics.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = generics
        .iter()
        .map(|g| match g {
            GenericParam::Type { name, bounds, .. } => {
                if bounds.is_empty() {
                    name.clone()
                } else {
                    let b: Vec<String> = bounds.iter().map(format_type_ref).collect();
                    format!("{name}: {}", b.join(" + "))
                }
            }
            GenericParam::Const { name, ty, .. } => match ty {
                Some(t) => format!("const {name}: {}", format_type_ref(t)),
                None => format!("const {name}"),
            },
        })
        .collect();
    format!("<{}>", inner.join(", "))
}

pub fn format_type_ref(ty: &TypeRef) -> String {
    let mut out = String::new();
    if ty.is_var {
        out.push_str("var ");
    }
    if let Some(elems) = &ty.tuple_elems {
        let parts: Vec<String> = elems.iter().map(format_type_ref).collect();
        out.push('(');
        out.push_str(&parts.join(", "));
        out.push(')');
    } else if let Some(fsig) = &ty.func_sig {
        let params: Vec<String> = fsig
            .params
            .iter()
            .map(|(m, p)| format!("{}{}", fmt_param_mode(*m), format_type_ref(p)))
            .collect();
        out.push_str(&format!(
            "func({}) -> {}",
            params.join(", "),
            format_type_ref(&fsig.ret)
        ));
    } else {
        out.push_str(&ty.path.join("."));
        if !ty.generics.is_empty() {
            let args: Vec<String> = ty
                .generics
                .iter()
                .map(|a| match a {
                    TypeArg::Type(t) => format_type_ref(t),
                    TypeArg::ConstInt(n, _) => n.to_string(),
                })
                .collect();
            out.push('<');
            out.push_str(&args.join(", "));
            out.push('>');
        }
    }
    if ty.nullable {
        out.push('?');
    }
    out
}

const fn fmt_param_mode(mode: ParamMode) -> &'static str {
    match mode {
        ParamMode::Val => "",
        ParamMode::Var => "var ",
        ParamMode::Move => "move ",
    }
}

const fn fmt_self_param(sp: SelfParam) -> &'static str {
    match sp {
        SelfParam::Val => "self",
        SelfParam::Var => "var self",
        SelfParam::Move => "move self",
    }
}

pub fn format_func_sig(f: &FuncDecl) -> String {
    let mut out = String::new();
    if f.is_pub {
        out.push_str("pub ");
    }
    out.push_str("func ");
    if let Some(recv) = &f.receiver {
        out.push_str(&format_type_ref(recv));
        out.push('.');
    }
    out.push_str(&f.name);
    out.push_str(&format_generics(&f.generics));
    out.push('(');
    let mut parts = Vec::new();
    if let Some(sp) = f.self_param {
        parts.push(fmt_self_param(sp).to_string());
    }
    for p in &f.params {
        let mut s = format!(
            "{}{}: {}",
            fmt_param_mode(p.mode),
            p.name,
            format_type_ref(&p.ty)
        );
        if p.is_variadic {
            s.push_str("...");
        }
        parts.push(s);
    }
    out.push_str(&parts.join(", "));
    out.push(')');
    let ret = format_type_ref(&f.return_type);
    if ret != "unit" {
        out.push_str(" -> ");
        out.push_str(&ret);
    }
    out
}

pub fn format_iface_method_sig(iface_name: &str, m: &InterfaceMethodSig) -> String {
    let mut parts = Vec::new();
    if let Some(sp) = m.self_param {
        parts.push(fmt_self_param(sp).to_string());
    }
    for p in &m.params {
        parts.push(format!(
            "{}{}: {}",
            fmt_param_mode(p.mode),
            p.name,
            format_type_ref(&p.ty)
        ));
    }
    let ret = format_type_ref(&m.return_type);
    let ret_str = if ret == "unit" {
        String::new()
    } else {
        format!(" -> {ret}")
    };
    format!(
        "func {iface_name}.{}{}{}){ret_str}",
        m.name,
        format_generics(&m.generics),
        format_args!("({}", parts.join(", "))
    )
}

pub fn format_struct_summary(s: &StructDecl) -> String {
    let mut out = String::new();
    if s.is_pub {
        out.push_str("pub ");
    }
    out.push_str("struct ");
    out.push_str(&s.name);
    out.push_str(&format_generics(&s.generics));
    if !s.implements.is_empty() {
        let impls: Vec<String> = s.implements.iter().map(format_type_ref).collect();
        out.push_str(": ");
        out.push_str(&impls.join(", "));
    }
    out.push_str(" { ... }");
    out
}

pub fn format_enum_summary(e: &EnumDecl) -> String {
    let mut out = String::new();
    if e.is_pub {
        out.push_str("pub ");
    }
    out.push_str("enum ");
    out.push_str(&e.name);
    out.push_str(&format_generics(&e.generics));
    let vars: Vec<&str> = e.variants.iter().map(|v| v.name.as_str()).collect();
    if !vars.is_empty() {
        out.push_str(" { ");
        out.push_str(&vars.join(", "));
        out.push_str(" }");
    }
    out
}

pub fn format_interface_summary(i: &InterfaceDecl) -> String {
    let mut out = String::new();
    if i.is_pub {
        out.push_str("pub ");
    }
    out.push_str("interface ");
    out.push_str(&i.name);
    out.push_str(&format_generics(&i.generics));
    if !i.supers.is_empty() {
        let sups: Vec<String> = i.supers.iter().map(format_type_ref).collect();
        out.push_str(": ");
        out.push_str(&sups.join(", "));
    }
    out
}

pub fn format_type_alias(a: &TypeAliasDecl) -> String {
    let vis = if a.is_pub { "pub " } else { "" };
    format!(
        "{vis}type {}{} = {}",
        a.name,
        format_generics(&a.generics),
        format_type_ref(&a.target)
    )
}

pub fn format_binding_summary(b: &BindingStmt, inferred: Option<&str>) -> String {
    let vis = if b.is_pub { "pub " } else { "" };
    let kw = match b.mutability {
        Mutability::Val => "val",
        Mutability::Var => "var",
    };
    let ty_str =
        b.ty.as_ref()
            .map(format_type_ref)
            .or_else(|| inferred.map(str::to_string));
    match ty_str {
        Some(t) => format!("{vis}{kw} {}: {t}", b.name),
        None => format!("{vis}{kw} {}", b.name),
    }
}

pub fn format_hir_type(reg: &TypeRegistry, ty: Type) -> String {
    match ty {
        Type::Trit => "trit".into(),
        Type::Bool => "bool".into(),
        Type::I3 => "i3".into(),
        Type::I9 => "i9".into(),
        Type::I27 => "i27".into(),
        Type::F27 => "f27".into(),
        Type::F54 => "f54".into(),
        Type::Unit => "unit".into(),
        Type::String => "str".into(),
        Type::Struct(id) => reg.structs.get(id.0).map_or_else(
            || "struct".into(),
            |s| {
                if s.is_tuple {
                    let elems: Vec<String> = s
                        .fields
                        .iter()
                        .map(|f| format_hir_type(reg, f.ty))
                        .collect();
                    format!("({})", elems.join(", "))
                } else {
                    s.name.clone()
                }
            },
        ),
        Type::Enum(id) => reg
            .enums
            .get(id.0)
            .map_or_else(|| "enum".into(), |e| e.name.clone()),
        Type::Vec(id) => reg.vecs.get(id.0).map_or_else(
            || "vec".into(),
            |v| format!("vec<{}, {}>", format_hir_type(reg, v.elem), v.len),
        ),
        Type::List(id) => reg.lists.get(id.0).map_or_else(
            || "list".into(),
            |l| format!("list<{}>", format_hir_type(reg, l.elem)),
        ),
        Type::Slice(id) => reg.slices.get(id.0).map_or_else(
            || "slice".into(),
            |s| format!("slice<{}>", format_hir_type(reg, s.elem)),
        ),
        Type::Ptr(id) => reg.ptrs.get(id.0).map_or_else(
            || "ptr".into(),
            |p| {
                let mut_kw = if p.is_var { "var " } else { "" };
                let q = if p.nullable { "?" } else { "" };
                format!("{mut_kw}ptr<{}>{q}", format_hir_type(reg, p.elem))
            },
        ),
        Type::IfaceView(id, is_var) => {
            let name = reg
                .ifaces
                .get(id.0)
                .map_or("interface", |i| i.name.as_str());
            if is_var {
                format!("var {name}")
            } else {
                name.to_string()
            }
        }
        Type::Func(id, is_var) => reg.func_types.get(id.0).map_or_else(
            || "func".into(),
            |f| {
                let ps: Vec<String> = f
                    .params
                    .iter()
                    .map(|(m, t)| format!("{}{}", fmt_param_mode(*m), format_hir_type(reg, *t)))
                    .collect();
                let mut_kw = if is_var { "var " } else { "" };
                format!(
                    "{mut_kw}func({}) -> {}",
                    ps.join(", "),
                    format_hir_type(reg, f.return_type)
                )
            },
        ),
    }
}

pub fn builtin_keyword_doc(word: &str) -> Option<(&'static str, &'static str)> {
    Some(match word {
        "trit" => (
            "trit",
            "Single balanced ternary digit with values `-1`, `0`, or `+1`.",
        ),
        "bool" => ("bool", "Boolean type (`true` or `false`)."),
        "i3" => (
            "i3",
            "3-trit balanced ternary integer (`-13..=13`, equivalent range for small signed tags).",
        ),
        "i9" => (
            "i9",
            "9-trit balanced ternary integer (`-9841..=9841`, tryte width).",
        ),
        "i27" => (
            "i27",
            "27-trit primary BTVM word integer (`-3_812_798_742_493..=3_812_798_742_493`).",
        ),
        "f27" => (
            "f27",
            "27-trit Balanced Ternary Floating-point scalar (`Float27`).",
        ),
        "f54" => (
            "f54",
            "54-trit Balanced Ternary Floating-point scalar (`Float54`).",
        ),
        "vec" => (
            "vec<T, N>",
            "Fixed-length vector accelerated via CPU AVX2/NEON and wgpu compute shaders.",
        ),
        "list" => (
            "list<T>",
            "Owned growable heap-allocated dynamic array with deterministic Drop cleanup.",
        ),
        "slice" => (
            "slice<T>",
            "Borrowed contiguous read-only view into a vector or list.",
        ),
        "str" => ("str", "Owned UTF-8 string value."),
        "ptr" => (
            "ptr<T>",
            "Typed memory pointer (`var ptr<T>` for mutable, `?` for nullable).",
        ),
        "Result" => (
            "enum Result<T, E>",
            "Fallible result enum (`Ok(T)` | `Err(E)`), supports trailing `?` propagation.",
        ),
        "Option" => (
            "enum Option<T>",
            "Optional value enum (`Some(T)` | `None`).",
        ),
        "asm" => (
            "asm { ... }",
            "Inline BTVM TASM assembly block (requires enclosing `unsafe` context).",
        ),
        "unsafe" => (
            "unsafe { ... }",
            "Allows raw pointer dereference, pointer arithmetic, and inline `asm`.",
        ),
        "func" => ("func", "Declares a function, method, or closure."),
        "val" => ("val", "Declares an immutable binding or value parameter."),
        "var" => (
            "var",
            "Declares a mutable binding, mutable parameter, or mutable borrow view.",
        ),
        "struct" => (
            "struct",
            "Declares a composite record or tuple struct type.",
        ),
        "enum" => ("enum", "Declares a tagged algebraic data type."),
        "interface" => (
            "interface",
            "Declares a trait/interface with optional default methods and super-interfaces.",
        ),
        "extend" => (
            "extend",
            "Implements an interface or adds methods to an existing type.",
        ),
        "match" => (
            "match",
            "Exhaustive pattern matching on enums, integers, booleans, or trits.",
        ),
        "use" => (
            "use",
            "Imports modules (`std.*`, local files, or package dependencies) into scope.",
        ),
        _ => return None,
    })
}
