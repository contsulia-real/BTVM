//! Call and method-dispatch checking submodules extracted from check.rs.

use super::*;

mod args;
mod builtins;
mod diag;
mod dispatch;
mod list_hof;
mod list_methods;
mod member;
mod methods;

impl<'a, 'ast> FnChecker<'a, 'ast> {
    #[inline(never)]
    pub(super) fn check_call(
        &mut self,
        name: &str,
        generics: &[TypeArg],
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if self.in_global_init {
            return Err(CompileError::new(
                span,
                "function calls are not allowed in global initializers",
            ));
        }
        if let Some(sig) = self.lookup_func(name, span)? {
            if !generics.is_empty() {
                return Err(CompileError::new(
                    span,
                    format!("function '{name}' is not generic"),
                ));
            }
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_call_with_args(&sig, name, &arg_refs, None, span);
        }
        if let Some(gfid) = self.lookup_generic_func(name, span)? {
            let (def_mod, fdecl) = self.checker.generic_funcs[gfid.0];
            let all_scopes = self.all_scopes;
            let mono_depth = self.mono_depth;
            let arg_refs: Vec<&Expr> = args.iter().collect();
            return self.check_generic_call_inferred(
                name,
                def_mod,
                &fdecl.generics,
                None,
                &fdecl.params,
                &fdecl.return_type,
                SubstEnv::empty(),
                generics,
                &arg_refs,
                None,
                hint,
                span,
                |checker, mono_args, sp| {
                    checker.instantiate_top_func(gfid, mono_args, all_scopes, mono_depth, sp)
                },
            );
        }
        if name == "panic" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, "`panic` is not generic"));
            }
            return self.check_panic_builtin(args, hint, span);
        }
        if name == "assert" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, "`assert` is not generic"));
            }
            return self.check_assert_builtin(args, span);
        }
        if name == "assert_eq" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, "`assert_eq` is not generic"));
            }
            return self.check_assert_eq_builtin(args, span);
        }
        if name == "select3" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, "`select3` is not generic"));
            }
            return self.check_select3_builtin(args, hint, span);
        }
        if name == "ptr_of" || name == "var_ptr_of" {
            if !generics.is_empty() {
                return Err(CompileError::new(span, format!("`{name}` is not generic")));
            }
            let is_var = name == "var_ptr_of";
            if !self.in_unsafe {
                return Err(CompileError::new(
                    span,
                    format!("`{name}(...)` requires an `unsafe {{ ... }}` block"),
                ));
            }
            if args.len() != 1 {
                return Err(CompileError::new(
                    span,
                    format!(
                        "`{name}` expects 1 addressable argument, found {}",
                        args.len()
                    ),
                ));
            }
            return self.check_ptr_of_builtin(&args[0], is_var, span);
        }
        Err(CompileError::new(
            span,
            format!("unknown function '{name}'"),
        ))
    }

    pub(super) fn check_ptr_of_builtin(
        &mut self,
        arg: &Expr,
        is_var: bool,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        let mut ast_steps: Vec<AssignStep> = Vec::new();
        let mut cur = arg;
        let base_root = loop {
            let cur_span = cur.span;
            match &cur.kind {
                ExprKind::Ident(base) => break AssignRoot::Ident(base.clone()),
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    expr: ptr,
                } => break AssignRoot::Deref(ptr.clone()),
                ExprKind::MemberAccess { target, member } => {
                    ast_steps.push(AssignStep::Field(member.clone(), cur_span));
                    cur = target;
                }
                ExprKind::Index { target, index } => {
                    ast_steps.push(AssignStep::Index(index.clone(), cur_span));
                    cur = target;
                }
                _ => {
                    return Err(CompileError::new(
                        arg.span,
                        "`ptr_of`/`var_ptr_of` argument must be an addressable variable, field, or vector element",
                    ));
                }
            }
        };
        ast_steps.reverse();
        let target = AssignTarget {
            root: base_root,
            steps: ast_steps,
            span: arg.span,
        };
        let (place, path_opt, is_fully_var, can_mutate_interior, label_name) =
            self.resolve_assign_place(&target)?;
        if let Some(ref p) = path_opt {
            if is_var {
                self.check_exclusive_borrow(p, arg.span, "take `var_ptr_of`")?;
            } else {
                self.check_shared_borrow(p, arg.span)?;
            }
        }
        if let TypedPlaceRoot::Var { id, is_global } = &place.root
            && !*is_global
            && !self.init.must_live.contains(id)
        {
            return Err(CompileError::new(
                arg.span,
                format!("variable '{label_name}' used before initialization or after move"),
            ));
        }
        let ptr_mut_ok = if place.steps.is_empty() {
            is_fully_var
        } else {
            can_mutate_interior
        };
        if is_var && !ptr_mut_ok {
            return Err(CompileError::new(
                arg.span,
                "cannot take mutable `var_ptr_of` to immutable `val` variable or field",
            ));
        }
        if matches!(place.ty, Type::Slice(_)) {
            return Err(CompileError::new(
                span,
                "cannot take the address of a borrowed variadic slice",
            ));
        }
        let pid = self.checker.types.intern_ptr(place.ty, is_var, false);
        Ok(TypedExpr {
            kind: TypedExprKind::PtrOf { place },
            ty: Type::Ptr(pid),
            span,
        })
    }

    pub(super) fn check_select3_builtin(
        &mut self,
        args: &[Expr],
        hint: Option<Type>,
        span: Span,
    ) -> Result<TypedExpr, CompileError> {
        if args.len() != 4 {
            return Err(CompileError::new(
                span,
                format!(
                    "`select3` expects 4 arguments (mask, neg, zero, pos), found {}",
                    args.len()
                ),
            ));
        }
        let mask = self.check_expr(&args[0], None)?;
        let Type::Vec(mvid) = mask.ty else {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must be `vec<trit, N>`, found `{}`",
                    self.checker.types.type_name(mask.ty)
                ),
            ));
        };
        let mdef = self.checker.types.vecs[mvid.0].clone();
        if mdef.elem != Type::Trit {
            return Err(CompileError::new(
                args[0].span,
                format!(
                    "`select3` mask must have element type `trit`, found `{}`",
                    self.checker.types.type_name(mask.ty)
                ),
            ));
        }
        let cand_hint = match hint {
            Some(Type::Vec(hvid)) if self.checker.types.vecs[hvid.0].len == mdef.len => {
                Some(Type::Vec(hvid))
            }
            _ => None,
        };
        let neg = self.check_expr(&args[1], cand_hint)?;
        let Type::Vec(vid) = neg.ty else {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` candidates must be vectors matching length {}, found `{}`",
                    mdef.len,
                    self.checker.types.type_name(neg.ty)
                ),
            ));
        };
        if self.checker.types.vecs[vid.0].len != mdef.len {
            return Err(CompileError::new(
                args[1].span,
                format!(
                    "`select3` length mismatch: mask has length {}, found `{}`",
                    mdef.len,
                    self.checker.types.type_name(neg.ty)
                ),
            ));
        }
        let zero = self.check_expr(&args[2], Some(neg.ty))?;
        let pos = self.check_expr(&args[3], Some(neg.ty))?;
        if zero.ty != neg.ty {
            return Err(CompileError::new(
                args[2].span,
                format!(
                    "`select3` third candidate type mismatch: expected `{}`, found `{}`",
                    self.checker.types.type_name(neg.ty),
                    self.checker.types.type_name(zero.ty)
                ),
            ));
        }
        if pos.ty != neg.ty {
            return Err(CompileError::new(
                args[3].span,
                format!(
                    "`select3` fourth candidate type mismatch: expected `{}`, found `{}`",
                    self.checker.types.type_name(neg.ty),
                    self.checker.types.type_name(pos.ty)
                ),
            ));
        }
        Ok(TypedExpr {
            kind: TypedExprKind::VecSelect3 {
                mask: Box::new(mask),
                neg: Box::new(neg),
                zero: Box::new(zero),
                pos: Box::new(pos),
                vec_id: vid,
            },
            ty: Type::Vec(vid),
            span,
        })
    }
}
