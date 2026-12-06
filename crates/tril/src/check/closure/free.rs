use std::collections::HashSet;

use crate::ast::{
    AssignRoot, AssignStep, Block, ClosureBody, ElseBranch, Expr, ExprKind, MatchBody, MatchNode,
    Pattern, PatternBinding, Stmt, StringInterpPart,
};

pub(super) fn collect_free_in_expr(
    expr: &Expr,
    bound: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    match &expr.kind {
        ExprKind::Ident(name) => {
            if !bound.contains(name) && !out.contains(name) {
                out.push(name.clone());
            }
        }
        ExprKind::Move(e)
        | ExprKind::Spread(e)
        | ExprKind::Try(e)
        | ExprKind::Unary { expr: e, .. }
        | ExprKind::Cast { expr: e, .. }
        | ExprKind::GenericInst { target: e, .. } => {
            collect_free_in_expr(e, bound, out);
        }
        ExprKind::StringInterp(parts) => {
            for p in parts {
                if let StringInterpPart::Expr(e) = p {
                    collect_free_in_expr(e, bound, out);
                }
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for (_, e, _) in fields {
                collect_free_in_expr(e, bound, out);
            }
        }
        ExprKind::VecLit(elems) | ExprKind::TupleLit(elems) => {
            for e in elems {
                collect_free_in_expr(e, bound, out);
            }
        }
        ExprKind::VecRepeat { value, .. } => collect_free_in_expr(value, bound, out),
        ExprKind::Range { start, end, .. } => {
            collect_free_in_expr(start, bound, out);
            collect_free_in_expr(end, bound, out);
        }
        ExprKind::Call { callee, args, .. } => {
            collect_free_in_expr(callee, bound, out);
            for a in args {
                collect_free_in_expr(a, bound, out);
            }
        }
        ExprKind::MemberAccess { target, .. } => collect_free_in_expr(target, bound, out),
        ExprKind::MemberCall { target, args, .. } => {
            collect_free_in_expr(target, bound, out);
            for a in args {
                collect_free_in_expr(a, bound, out);
            }
        }
        ExprKind::Index { target, index } => {
            collect_free_in_expr(target, bound, out);
            collect_free_in_expr(index, bound, out);
        }
        ExprKind::PrefixCall { arg, .. } => collect_free_in_expr(arg, bound, out),
        ExprKind::InfixCall { lhs, rhs, .. } | ExprKind::Binary { lhs, rhs, .. } => {
            collect_free_in_expr(lhs, bound, out);
            collect_free_in_expr(rhs, bound, out);
        }
        ExprKind::UnsafeBlock(b) => collect_free_in_block(b, bound, out),
        ExprKind::IfExpr {
            cond,
            then_block,
            else_block,
        } => {
            collect_free_in_expr(cond, bound, out);
            collect_free_in_block(then_block, bound, out);
            collect_free_in_block(else_block, bound, out);
        }
        ExprKind::Match(m) => collect_free_in_match(m, bound, out),
        ExprKind::Closure { params, body, .. } => {
            let mut inner_bound = bound.clone();
            for p in params {
                inner_bound.insert(p.name.clone());
            }
            match body {
                ClosureBody::Expr(e) => collect_free_in_expr(e, &mut inner_bound, out),
                ClosureBody::Block(b) => collect_free_in_block(b, &mut inner_bound, out),
            }
        }
        ExprKind::IntLit(_)
        | ExprKind::TritLit { .. }
        | ExprKind::FloatLit(_)
        | ExprKind::BoolLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::NullLit => {}
    }
}

fn collect_free_in_match(m: &MatchNode, bound: &mut HashSet<String>, out: &mut Vec<String>) {
    collect_free_in_expr(&m.scrutinee, bound, out);
    for arm in &m.arms {
        let mut arm_bound = bound.clone();
        if let Pattern::Path { bindings, .. } = &arm.pattern {
            for b in bindings {
                if let PatternBinding::Ident(n, _) = b {
                    arm_bound.insert(n.clone());
                }
            }
        }
        match &arm.body {
            MatchBody::Expr(e) => collect_free_in_expr(e, &mut arm_bound, out),
            MatchBody::Block(b) => collect_free_in_block(b, &mut arm_bound, out),
        }
    }
}

pub(super) fn collect_free_in_block(
    block: &Block,
    bound: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut local_bound = bound.clone();
    for stmt in &block.stmts {
        collect_free_in_stmt(stmt, &mut local_bound, out);
    }
}

fn collect_free_in_stmt(stmt: &Stmt, bound: &mut HashSet<String>, out: &mut Vec<String>) {
    match stmt {
        Stmt::Binding(b) => {
            if let Some(init) = &b.init {
                collect_free_in_expr(init, bound, out);
            }
            bound.insert(b.name.clone());
        }
        Stmt::TupleDestruct { names, init, .. } => {
            collect_free_in_expr(init, bound, out);
            for n in names.iter().flatten() {
                bound.insert(n.clone());
            }
        }
        Stmt::LocalFunc(f) => {
            bound.insert(f.name.clone());
        }
        Stmt::Assign { target, value, .. } => {
            match &target.root {
                AssignRoot::Ident(name) => {
                    if !bound.contains(name) && !out.contains(name) {
                        out.push(name.clone());
                    }
                }
                AssignRoot::Deref(e) => collect_free_in_expr(e, bound, out),
            }
            for step in &target.steps {
                if let AssignStep::Index(idx, _) = step {
                    collect_free_in_expr(idx, bound, out);
                }
            }
            collect_free_in_expr(value, bound, out);
        }
        Stmt::If {
            cond,
            then_block,
            else_branch,
            ..
        } => {
            collect_free_in_expr(cond, bound, out);
            collect_free_in_block(then_block, bound, out);
            if let Some(eb) = else_branch {
                match eb {
                    ElseBranch::ElseIf(inner) => collect_free_in_stmt(inner, bound, out),
                    ElseBranch::Block(b) => collect_free_in_block(b, bound, out),
                }
            }
        }
        Stmt::While { cond, body, .. } => {
            collect_free_in_expr(cond, bound, out);
            collect_free_in_block(body, bound, out);
        }
        Stmt::Loop { body, .. } | Stmt::Unsafe { body, .. } => {
            collect_free_in_block(body, bound, out);
        }
        Stmt::For {
            var_name,
            tuple_names,
            iter,
            body,
            ..
        } => {
            collect_free_in_expr(iter, bound, out);
            let mut loop_bound = bound.clone();
            if !var_name.is_empty() {
                loop_bound.insert(var_name.clone());
            }
            for n in tuple_names.iter().flatten() {
                loop_bound.insert(n.clone());
            }
            collect_free_in_block(body, &mut loop_bound, out);
        }
        Stmt::Match(m) => collect_free_in_match(m, bound, out),
        Stmt::Return { value: Some(v), .. } | Stmt::Expr { expr: v, .. } => {
            collect_free_in_expr(v, bound, out);
        }
        Stmt::Asm(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Return { value: None, .. } => {}
    }
}
