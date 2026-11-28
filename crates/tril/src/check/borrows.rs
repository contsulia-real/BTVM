//! Lexical interface views follow the same control-flow edges as definite initialization.
use super::*;

type Root = (VarId, bool);
type Origins = Vec<BorrowOrigin>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BorrowOrigin {
    // Incoming views and expression temporaries have no concrete root in this frame.
    path: Option<PlacePath>,
    exclusive: bool,
    min_depth: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BorrowFacts {
    pub(super) var_borrows: HashMap<Root, Origins>,
}

#[derive(Default)]
pub(super) struct ExprBorrows {
    pub(super) iter_sources: HashMap<VarId, Root>,
    pub(super) var_scope_depth: HashMap<VarId, usize>,
    // Snapshot each child at evaluation time. A later argument or branch can change its source.
    last_borrows: HashMap<(usize, usize), Origins>,
}

fn union_into(dest: &mut Origins, sources: impl IntoIterator<Item = BorrowOrigin>) {
    for origin in sources {
        if !dest.contains(&origin) {
            dest.push(origin);
        }
    }
}

impl InitState {
    pub(super) fn join_borrows(&self, other: &Self) -> Rc<BorrowFacts> {
        if Rc::ptr_eq(&self.borrows, &other.borrows) {
            return self.borrows.clone();
        }
        let mut facts = BorrowFacts::default();
        for state in [self, other] {
            for (&root, origins) in &state.borrows.var_borrows {
                if root.1 || state.may_live.contains(&root.0) {
                    union_into(
                        facts.var_borrows.entry(root).or_default(),
                        origins.iter().cloned(),
                    );
                }
            }
        }
        Rc::new(facts)
    }
}

impl FnChecker<'_, '_> {
    pub(super) fn register_param_borrows(&mut self, id: VarId, ty: Type) {
        let view = self.checker.types.contains_iface_view(ty);
        self.expr_borrows
            .var_scope_depth
            .insert(id, if view { 1 } else { 2 });
        if view {
            Rc::make_mut(&mut self.init.borrows).var_borrows.insert(
                (id, false),
                vec![BorrowOrigin {
                    path: None,
                    exclusive: false,
                    min_depth: 1,
                }],
            );
        }
    }

    pub(super) fn pop_borrow_scope(&mut self) {
        if let Some(scope) = self.local_scopes.pop() {
            for var in scope.values() {
                Rc::make_mut(&mut self.init.borrows)
                    .var_borrows
                    .remove(&(var.id, false));
            }
        }
    }

    /// Keep evaluated arguments and aggregate elements borrowed during evaluation of their siblings.
    pub(super) fn hold_expr_borrows(&mut self, expr: &TypedExpr) {
        for origin in self.expr_origins(expr) {
            if let Some(path) = origin.path {
                self.active_borrows.push(ActiveBorrow {
                    path,
                    exclusive: origin.exclusive,
                    reason: "earlier interface view",
                });
            }
        }
    }

    #[inline(never)]
    pub(super) fn propagate_var_argument_borrows(
        &mut self,
        params: &[(ParamMode, String, Type)],
        args: &[TypedExpr],
        span: Span,
    ) -> Result<(), CompileError> {
        for (idx, ((mode, _, ty), arg)) in params.iter().zip(args).enumerate() {
            let place = self
                .extract_path_from_typed_expr(arg)
                .or_else(|| match arg.kind {
                    TypedExprKind::Move { id } => Some(PlacePath {
                        root: (id, false),
                        steps: Vec::new(),
                    }),
                    _ => None,
                });
            if let Some(place) = &place {
                for (other_idx, other) in args.iter().enumerate() {
                    if other_idx == idx {
                        continue;
                    }
                    if self.expr_origins(other).iter().any(|origin| {
                        (origin.exclusive || *mode != ParamMode::Val)
                            && origin
                                .path
                                .as_ref()
                                .is_some_and(|p| paths_overlap(p, place))
                    }) {
                        return Err(CompileError::new(
                            span,
                            "call argument overlaps a borrowed interface view",
                        ));
                    }
                }
            }
            if *mode != ParamMode::Var || !self.checker.types.contains_iface_view(*ty) {
                continue;
            }
            let mut origins = Vec::new();
            for (other_idx, other) in args.iter().enumerate() {
                if other_idx != idx {
                    union_into(&mut origins, self.expr_origins(other));
                }
            }
            let root = self.extract_path_from_typed_expr(arg).map(|p| p.root);
            self.store_origins(root, true, origins, span)?;
        }
        Ok(())
    }

    fn root_depth(&self, (id, global): Root) -> usize {
        if global {
            0
        } else {
            self.expr_borrows.var_scope_depth[&id]
        }
    }

    pub(super) fn check_live_view_borrows(
        &self,
        path: &PlacePath,
        exclusive: bool,
        span: Span,
        action: &str,
    ) -> Result<(), CompileError> {
        for (&(id, global), origins) in &self.init.borrows.var_borrows {
            if !global && !self.init.may_live.contains(&id) {
                continue;
            }
            if origins.iter().any(|origin| {
                (exclusive || origin.exclusive)
                    && origin.path.as_ref().is_some_and(|p| paths_overlap(p, path))
            }) {
                return Err(CompileError::new(
                    span,
                    format!("cannot {action} place while borrowed by a live interface view"),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_escape(
        &self,
        origins: &[BorrowOrigin],
        depth: usize,
        span: Span,
    ) -> Result<(), CompileError> {
        if origins.iter().any(|origin| origin.min_depth > depth) {
            return Err(CompileError::new(
                span,
                "interface borrow escapes the lifetime of its source",
            ));
        }
        Ok(())
    }

    fn store_origins(
        &mut self,
        root: Option<Root>,
        projected: bool,
        origins: Origins,
        span: Span,
    ) -> Result<(), CompileError> {
        if let Some((id, false)) = root {
            if let Some(&source) = self.expr_borrows.iter_sources.get(&id) {
                self.store_origins(Some(source), true, origins.clone(), span)?;
            }
        }
        let depth = root.map_or(0, |root| self.root_depth(root));
        self.validate_escape(&origins, depth, span)?;
        if let Some(root) = root {
            let map = &mut Rc::make_mut(&mut self.init.borrows).var_borrows;
            if projected {
                if !origins.is_empty() {
                    union_into(map.entry(root).or_default(), origins);
                }
            } else if origins.is_empty() {
                map.remove(&root);
            } else {
                map.insert(root, origins);
            }
        }
        Ok(())
    }

    #[inline(never)]
    pub(super) fn check_stmt(&mut self, stmt: &Stmt) -> Result<Vec<TypedStmt>, CompileError> {
        let typed = self.type_check_stmt(stmt)?;
        for item in &typed {
            match item {
                TypedStmt::Assign { target, value }
                    if self.checker.types.contains_iface_view(value.ty) =>
                {
                    let root = match target.root {
                        TypedPlaceRoot::Var { id, is_global } => Some((id, is_global)),
                        TypedPlaceRoot::Deref(_) => None,
                    };
                    self.store_origins(
                        root,
                        !target.steps.is_empty(),
                        self.expr_origins(value),
                        value.span,
                    )?;
                }
                TypedStmt::Return { value: Some(value) } => {
                    self.validate_escape(&self.expr_origins(value), 1, value.span)?;
                }
                _ => {}
            }
        }
        Ok(typed)
    }

    /// Look up the child's snapshot before consulting current variable state.
    pub(super) fn expr_origins(&self, expr: &TypedExpr) -> Origins {
        if !self.checker.types.contains_iface_view(expr.ty) {
            return Vec::new();
        }
        if let Some(origins) = self
            .expr_borrows
            .last_borrows
            .get(&(expr.span.start, expr.span.end))
        {
            return origins.clone();
        }
        self.derive_origins(expr)
    }

    #[inline(never)]
    fn derive_origins(&self, expr: &TypedExpr) -> Origins {
        use TypedExprKind::*;
        let mut origins = Vec::new();
        let mut add = |e: &TypedExpr| union_into(&mut origins, self.expr_origins(e));
        match &expr.kind {
            Var { id, is_global } => {
                return self
                    .init
                    .borrows
                    .var_borrows
                    .get(&(*id, *is_global))
                    .cloned()
                    .unwrap_or_default()
            }
            Move { id } => {
                return self
                    .init
                    .borrows
                    .var_borrows
                    .get(&(*id, false))
                    .cloned()
                    .unwrap_or_default()
            }
            MakeIfaceView { expr, is_var, .. } => {
                add(expr);
                let path = self.extract_path_from_typed_expr(expr);
                let min_depth = path
                    .as_ref()
                    .map_or(usize::MAX, |p| self.root_depth(p.root));
                union_into(
                    &mut origins,
                    [BorrowOrigin {
                        path,
                        min_depth,
                        exclusive: *is_var,
                    }],
                );
            }
            IfaceCall { receiver, args, .. } => {
                add(receiver);
                args.iter().for_each(add);
            }
            Call { args, .. } | VecLit { elems: args, .. } | ListOp { args, .. } => {
                args.iter().for_each(add)
            }
            StructLit { fields, .. } | EnumConstruct { args: fields, .. } => {
                for (_, value) in fields {
                    add(value);
                }
            }
            UnsafeBlock {
                val: Some(value), ..
            }
            | Cast { expr: value, .. }
            | Try { expr: value, .. }
            | VecRepeat { value, .. }
            | FieldAccess { base: value, .. }
            | Index { target: value, .. }
            | ListIndex { target: value, .. } => add(value),
            IfExpr {
                then_val, else_val, ..
            } => {
                add(then_val);
                add(else_val);
            }
            MatchExpr { arms, .. } => {
                for arm in arms {
                    if let Some(value) = &arm.result {
                        add(value);
                    }
                }
            }
            _ => {}
        }
        origins
    }

    #[inline(never)]
    pub(super) fn check_expr_ctx_inner(
        &mut self,
        expr: &Expr,
        hint: Option<Type>,
        consume: bool,
        check_borrow: bool,
    ) -> Result<TypedExpr, CompileError> {
        let saved = self.active_borrows.len();
        let typed = self.type_check_expr(expr, hint, consume, check_borrow);
        self.active_borrows.truncate(saved);
        let typed = typed?;
        match &typed.kind {
            TypedExprKind::MakeIfaceView {
                expr: source,
                is_var,
                ..
            } => {
                if let Some(path) = self.extract_path_from_typed_expr(source) {
                    if *is_var {
                        self.check_exclusive_borrow(&path, source.span, "mutably borrow")?;
                    } else {
                        self.check_shared_borrow(&path, source.span)?;
                    }
                }
            }
            TypedExprKind::ListOp {
                op: ListOp::Push | ListOp::TryPush,
                args,
                ..
            } if self.checker.types.contains_iface_view(args[1].ty) => {
                let receiver = self.extract_path_from_typed_expr(&args[0]);
                let origins = self.expr_origins(&args[1]);
                if receiver.as_ref().is_some_and(|recv| {
                    origins
                        .iter()
                        .any(|o| o.path.as_ref().is_some_and(|p| paths_overlap(p, recv)))
                }) {
                    return Err(CompileError::new(
                        args[1].span,
                        "cannot grow a list while borrowing its storage",
                    ));
                }
                self.store_origins(receiver.map(|p| p.root), true, origins, args[1].span)?;
            }
            TypedExprKind::ListOp {
                op: ListOp::Clear,
                args,
                ..
            } => {
                if let Some(path) = self.extract_path_from_typed_expr(&args[0]) {
                    if path.steps.is_empty() {
                        Rc::make_mut(&mut self.init.borrows)
                            .var_borrows
                            .remove(&path.root);
                    }
                }
            }
            TypedExprKind::Try {
                expr: source,
                err_ty,
                ..
            } if self.checker.types.contains_iface_view(*err_ty) => {
                self.validate_escape(&self.expr_origins(source), 1, source.span)?;
            }
            _ => {}
        }
        if self.checker.types.contains_iface_view(typed.ty) {
            let origins = self.derive_origins(&typed);
            self.expr_borrows
                .last_borrows
                .insert((typed.span.start, typed.span.end), origins);
        }
        Ok(typed)
    }
}
