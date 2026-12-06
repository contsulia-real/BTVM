//! Lexical interface views follow the same control-flow edges as definite initialization.
use super::*;

type Root = (VarId, bool);
type Origins = Vec<BorrowOrigin>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BorrowOrigin {
    // Incoming views and expression temporaries have no concrete root in this frame.
    pub(super) path: Option<PlacePath>,
    pub(super) from_call: Option<BorrowCall>,
    incoming_param: Option<VarId>,
    pub(super) exclusive: bool,
    pub(super) from_readonly_slice: bool,
    pub(super) min_depth: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BorrowFacts {
    pub(super) var_borrows: HashMap<PlacePath, Origins>,
}

#[derive(Default)]
pub(super) struct ExprBorrows {
    pub(super) iter_sources: HashMap<VarId, Root>,
    pub(super) var_scope_depth: HashMap<VarId, usize>,
    // Snapshot each child at evaluation time. A later argument or branch can change its source.
    pub(super) returned_globals: Vec<global_views::GlobalSource>,
    clears_var_params: Vec<bool>,
    last_borrows: HashMap<(usize, usize, Type), Origins>,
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
            for (path, origins) in &state.borrows.var_borrows {
                if path.root.1 || state.may_live.contains(&path.root.0) {
                    union_into(
                        facts.var_borrows.entry(path.clone()).or_default(),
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
        self.expr_borrows.var_scope_depth.insert(id, 2);
        let tracked = self.locals[id.0].is_var && self.checker.types.contains_iface_view(ty);
        self.expr_borrows.clears_var_params.push(tracked);
        let from_readonly_slice = matches!(ty, Type::Slice(_));
        let origin = BorrowOrigin {
            path: None,
            from_call: None,
            incoming_param: tracked.then_some(id),
            from_readonly_slice,
            exclusive: false,
            min_depth: if from_readonly_slice { 2 } else { 1 },
        };
        // A definite write to one field must kill that field's incoming borrows only.
        let mut pending = vec![(PlacePath::from((id, false)), ty)];
        while let Some((path, ty)) = pending.pop() {
            if !self.checker.types.contains_iface_view(ty) {
                continue;
            }
            if let (true, Type::Struct(sid)) = (tracked, ty) {
                for (idx, field) in self.checker.types.structs[sid.0].fields.iter().enumerate() {
                    let mut child = path.clone();
                    child.steps.push(PathStep::Field(idx));
                    pending.push((child, field.ty));
                }
            } else {
                Rc::make_mut(&mut self.init.borrows)
                    .var_borrows
                    .insert(path, vec![origin.clone()]);
            }
        }
    }

    pub(super) fn pop_borrow_scope(&mut self) {
        if let Some(scope) = self.local_scopes.pop() {
            for var in scope.values() {
                Rc::make_mut(&mut self.init.borrows)
                    .var_borrows
                    .retain(|path, _| path.root != (var.id, false));
            }
        }
    }

    /// Keep evaluated arguments and aggregate elements borrowed during evaluation of their siblings.
    pub(super) fn hold_expr_borrows(&mut self, expr: &TypedExpr) {
        self.hold_origins(&self.expr_origins(expr), expr.span);
    }

    pub(super) fn hold_origins(&mut self, origins: &[BorrowOrigin], span: Span) {
        for origin in origins {
            let source = origin
                .path
                .clone()
                .map(ActiveSource::Place)
                .or_else(|| origin.from_call.map(ActiveSource::Returned));
            if let Some(source) = source {
                self.active_borrows.push(ActiveBorrow {
                    source,
                    exclusive: origin.exclusive,
                    reason: "earlier interface view",
                    span,
                });
            }
        }
    }

    #[inline(never)]
    pub(super) fn propagate_var_argument_borrows(
        &mut self,
        callee: Option<FuncId>,
        params: &[(ParamMode, String, Type)],
        args: &[TypedExpr],
        span: Span,
    ) -> Result<(), CompileError> {
        for (idx, ((mode, _, ty), arg)) in params.iter().zip(args).enumerate() {
            if *mode != ParamMode::Val && Self::is_slice_element(arg) {
                return Err(CompileError::new(
                    arg.span,
                    "variadic slice elements cannot be passed to var or move parameters",
                ));
            }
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
                    let other_origins = self.expr_origins(other);
                    self.check_returned_argument_alias(place, *mode, &other_origins, span);
                    if other_origins.iter().any(|origin| {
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
            let clears = callee
                .and_then(|id| self.checker.func_clears_var_params.get(&id))
                .and_then(|flags| flags.get(idx))
                .copied()
                .unwrap_or(false);
            let mut origins = Vec::new();
            if !clears {
                for (other_idx, other) in args.iter().enumerate() {
                    if other_idx != idx {
                        union_into(&mut origins, self.expr_origins(other));
                    }
                }
            }
            let path = self.extract_path_from_typed_expr(arg);
            self.store_origins(path, !clears, origins, span)?;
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
        let live = &self.init.may_live;
        for (view_path, origins) in &self.init.borrows.var_borrows {
            if !(view_path.root.1 || live.contains(&view_path.root.0)) {
                continue;
            }
            if origins.iter().any(|origin| {
                (exclusive || origin.exclusive)
                    && origin.path.as_ref().is_some_and(|p| paths_overlap(p, path))
            }) {
                let mut err = CompileError::new(
                    span,
                    format!("cannot {action} place while borrowed by a live interface view"),
                );
                if !view_path.root.1
                    && let Some(&view_span) = self.var_decl_spans.get(&view_path.root.0)
                {
                    err = err.with_note(
                        view_span,
                        format!(
                            "live interface view '{}' declared here",
                            self.locals[view_path.root.0.0].name
                        ),
                    );
                }
                return Err(err);
            }
        }
        Ok(())
    }

    pub(super) fn live_view_origins(&self) -> impl Iterator<Item = &BorrowOrigin> + use<'_> {
        let live = &self.init.may_live;
        self.init
            .borrows
            .var_borrows
            .iter()
            .filter(move |(p, _)| p.root.1 || live.contains(&p.root.0))
            .flat_map(|(_, origins)| origins)
    }

    // Evaluating the receiver copies its descriptor before evaluating the arguments.
    // Hold its backing places, while allowing the descriptor slot itself to be rebound.
    pub(super) fn receiver_origins(&self, receiver: &TypedExpr) -> Origins {
        let mut origins = self.expr_origins(receiver);
        if let Some(path) = self.extract_path_from_typed_expr(receiver) {
            origins.retain(|origin| origin.path.as_ref() != Some(&path));
        }
        origins
    }

    #[inline(never)]
    pub(super) fn propagate_receiver_borrows(
        &mut self,
        receiver: &[BorrowOrigin],
        recv_path: Option<&PlacePath>,
        mut_self: bool,
        args: &[TypedExpr],
        span: Span,
    ) -> Result<(), CompileError> {
        let mut stored = Vec::new();
        for arg in args {
            for origin in self.expr_origins(arg) {
                if let Some(p) = &origin.path
                    && (recv_path
                        .is_some_and(|r| (mut_self || origin.exclusive) && paths_overlap(r, p))
                        || receiver.iter().any(|r| {
                            (mut_self || r.exclusive || origin.exclusive)
                                && r.path.as_ref().is_some_and(|q| paths_overlap(q, p))
                        }))
                {
                    return Err(CompileError::new(
                        span,
                        "argument overlaps borrowed interface receiver",
                    ));
                }
                union_into(&mut stored, [origin]);
            }
        }
        if mut_self && !stored.is_empty() {
            for origin in receiver {
                if let Some(path) = &origin.path {
                    self.store_origins(Some(path.clone()), true, stored.clone(), span)?;
                } else if let Some(call) = origin.from_call {
                    self.record_returned_global_store(call, &stored, span);
                } else {
                    self.validate_escape(&stored, origin.min_depth, span)?;
                }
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

    fn same_root_drop_conflict(
        &self,
        root_ty: Type,
        dst_steps: &[PathStep],
        src_steps: &[PathStep],
    ) -> bool {
        let mut cur_ty = root_ty;
        let mut i = 0;
        loop {
            if !self.checker.types.needs_drop(cur_ty) {
                return false;
            }
            match (dst_steps.get(i), src_steps.get(i)) {
                (Some(PathStep::Field(d)), Some(PathStep::Field(s))) => {
                    let Type::Struct(sid) = cur_ty else {
                        return true;
                    };
                    let fields = &self.checker.types.structs[sid.0].fields;
                    if d == s {
                        cur_ty = fields[*d].ty;
                        i += 1;
                        continue;
                    }
                    if d < s {
                        return self.checker.types.needs_drop(fields[*s].ty)
                            && self.checker.types.needs_drop(fields[*d].ty);
                    }
                    return false;
                }
                (Some(PathStep::ConstIndex(d)), Some(PathStep::ConstIndex(s))) => {
                    let Type::Vec(vid) = cur_ty else {
                        return true;
                    };
                    let elem = self.checker.types.vecs[vid.0].elem;
                    if d == s {
                        cur_ty = elem;
                        i += 1;
                        continue;
                    }
                    return d < s && self.checker.types.needs_drop(elem);
                }
                (None, None) => return false,
                _ => return true,
            }
        }
    }

    fn store_origins(
        &mut self,
        path: Option<PlacePath>,
        weak: bool,
        origins: Origins,
        span: Span,
    ) -> Result<(), CompileError> {
        let Some(path) = path else {
            return self.validate_escape(&origins, 0, span);
        };
        let mut depth = self.root_depth(path.root);
        if let (id, false) = path.root {
            if let Some(&source) = self.expr_borrows.iter_sources.get(&id) {
                self.store_origins(Some(source.into()), true, origins.clone(), span)?;
            } else if self.locals[id.0].is_param && self.locals[id.0].is_var {
                depth = 1;
            }

            // Owned locals in one scope drop in reverse declaration order (and fields/vecs too).
            if self.checker.types.needs_drop(self.locals[id.0].ty)
                && origins.iter().any(|origin| {
                    origin.path.as_ref().is_some_and(|source| {
                        let (source_id, global) = source.root;
                        if global || self.root_depth(source.root) != depth {
                            return false;
                        }
                        if source_id.0 > id.0 {
                            (!self.locals[source_id.0].is_param
                                || self.locals[source_id.0].is_move_param)
                                && self.checker.types.needs_drop(self.locals[source_id.0].ty)
                        } else {
                            source_id == id
                                && self.same_root_drop_conflict(
                                    self.locals[id.0].ty,
                                    &path.steps,
                                    &source.steps,
                                )
                        }
                    })
                })
            {
                return Err(CompileError::new(
                    span,
                    "interface borrow would outlive its source's drop",
                ));
            }
        }
        self.validate_escape(&origins, depth, span)?;
        let map = &mut Rc::make_mut(&mut self.init.borrows).var_borrows;
        if !weak && !path.steps.contains(&PathStep::DynIndex) {
            map.retain(|p, _| p.root != path.root || !p.steps.starts_with(&path.steps));
        }
        if !origins.is_empty() {
            union_into(map.entry(path).or_default(), origins);
        }
        Ok(())
    }

    #[inline(never)]
    pub(super) fn store_value(
        &mut self,
        path: Option<PlacePath>,
        value: &TypedExpr,
    ) -> Result<(), CompileError> {
        let Some(path) = path else {
            return self.validate_escape(&self.expr_origins(value), 0, value.span);
        };
        // Literal fields and vector elements are definite, independent storage locations.
        match &value.kind {
            TypedExprKind::StructLit { struct_id, fields } => {
                self.store_origins(Some(path.clone()), false, Vec::new(), value.span)?;
                for (offset, field) in fields {
                    if self.checker.types.contains_iface_view(field.ty) {
                        let idx = self.checker.types.structs[struct_id.0]
                            .fields
                            .iter()
                            .position(|f| f.offset_trits == *offset)
                            .expect("typed struct field");
                        let mut target = path.clone();
                        target.steps.push(PathStep::Field(idx));
                        self.store_value(Some(target), field)?;
                    }
                }
                Ok(())
            }
            TypedExprKind::VecLit { elems, .. } => {
                self.store_origins(Some(path.clone()), false, Vec::new(), value.span)?;
                for (idx, elem) in elems.iter().enumerate() {
                    let mut target = path.clone();
                    target.steps.push(PathStep::ConstIndex(idx as u32));
                    self.store_value(Some(target), elem)?;
                }
                Ok(())
            }
            _ => self.store_origins(Some(path), false, self.expr_origins(value), value.span),
        }
    }

    fn record_exit_var_param_clears(&mut self, exit_expr: Option<&TypedExpr>) {
        let exit_origins = exit_expr.map(|e| self.expr_origins(e));
        for (param_idx, clears) in self.expr_borrows.clears_var_params.iter_mut().enumerate() {
            if !*clears {
                continue;
            }
            let pid = VarId(param_idx);
            let still_live = self.init.borrows.var_borrows.iter().any(|(path, origins)| {
                path.root == (pid, false) || origins.iter().any(|o| o.incoming_param == Some(pid))
            });
            let escapes_exit = exit_origins
                .as_ref()
                .is_some_and(|origins| origins.iter().any(|o| o.incoming_param == Some(pid)));
            if still_live || escapes_exit {
                *clears = false;
            }
        }
    }

    pub(super) fn finish_var_param_clears(&mut self, id: FuncId) {
        if self.reachable {
            self.record_exit_var_param_clears(None);
        }
        let clears = std::mem::take(&mut self.expr_borrows.clears_var_params);
        if clears.iter().any(|&c| c) {
            self.checker.func_clears_var_params.insert(id, clears);
        }
    }

    #[inline(never)]
    pub(super) fn check_stmt(&mut self, stmt: &Stmt) -> Result<Vec<TypedStmt>, CompileError> {
        let typed = self.type_check_stmt(stmt)?;
        for item in &typed {
            match item {
                TypedStmt::Assign { target, value }
                    if target.steps.is_empty()
                        && self.checker.types.contains_iface_view(value.ty) =>
                {
                    let root = match target.root {
                        TypedPlaceRoot::Var { id, is_global } => Some((id, is_global)),
                        TypedPlaceRoot::Deref(_) => None,
                    };
                    self.store_value(root.map(PlacePath::from), value)?;
                }
                TypedStmt::Return { value } => {
                    if let Some(value) = value {
                        let origins = self.expr_origins(value);
                        self.validate_escape(&origins, 1, value.span)?;
                        self.record_global_return(&origins);
                    }
                    self.record_exit_var_param_clears(value.as_ref());
                }
                _ => {}
            }
        }
        Ok(typed)
    }

    fn path_has_readonly_slice(&self, path: &PlacePath) -> bool {
        self.init.borrows.var_borrows.iter().any(|(slot, origins)| {
            paths_overlap(slot, path) && origins.iter().any(|o| o.from_readonly_slice)
        })
    }

    pub(super) fn check_view_copy(&self, expr: &TypedExpr) -> Result<(), CompileError> {
        if !self.checker.types.is_move(expr.ty)
            && self.checker.types.contains_var_iface_view(expr.ty)
            && !Self::is_slice_element(expr)
            && let Some(path) = self.extract_path_from_typed_expr(expr)
            && !self.path_has_readonly_slice(&path)
        {
            self.check_exclusive_borrow(&path, expr.span, "copy mutable view")?;
        }
        Ok(())
    }

    /// Look up the child's snapshot before consulting current variable state.
    pub(super) fn expr_origins(&self, expr: &TypedExpr) -> Origins {
        if !self.checker.types.contains_iface_view(expr.ty) {
            return Vec::new();
        }
        if let Some(origins) =
            self.expr_borrows
                .last_borrows
                .get(&(expr.span.start, expr.span.end, expr.ty))
        {
            return origins.clone();
        }
        self.derive_origins(expr)
    }

    #[inline(never)]
    fn derive_origins(&self, expr: &TypedExpr) -> Origins {
        use TypedExprKind::*;
        let mut origins = Vec::new();
        let is_move_expr = matches!(expr.kind, Move { .. });
        if let Some(path) = self
            .extract_path_from_typed_expr(expr)
            .or_else(|| match expr.kind {
                Move { id } => Some((id, false).into()),
                _ => None,
            })
        {
            for (slot, stored) in &self.init.borrows.var_borrows {
                if paths_overlap(slot, &path) {
                    union_into(&mut origins, stored.iter().cloned());
                }
            }
            if !is_move_expr
                && self.checker.types.contains_var_iface_view(expr.ty)
                && !Self::is_slice_element(expr)
                && !origins.iter().any(|o| o.from_readonly_slice)
            {
                // Copying a place that holds a mutable interface view (directly or inside
                // a composite) locks its slot as an exclusive source, while preserving
                // incoming by-value parameter lifetimes out of the frame.
                let (id, global) = path.root;
                let min_depth = if !global
                    && path.steps.is_empty()
                    && self.locals[id.0].is_param
                    && !self.locals[id.0].is_var
                    && !self.locals[id.0].is_move_param
                {
                    1
                } else {
                    self.root_depth(path.root)
                };
                union_into(
                    &mut origins,
                    [BorrowOrigin {
                        min_depth,
                        path: Some(path),
                        exclusive: true,
                        from_readonly_slice: false,
                        from_call: None,
                        incoming_param: None,
                    }],
                );
            }
            return origins;
        }
        let mut add = |e: &TypedExpr| union_into(&mut origins, self.expr_origins(e));
        match &expr.kind {
            Cast { expr: source, .. } if matches!(expr.ty, Type::IfaceView(_, false)) => {
                origins = self.expr_origins(source);
                for origin in &mut origins {
                    origin.exclusive = false;
                }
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
                        from_call: None,
                        incoming_param: None,
                        min_depth,
                        exclusive: *is_var,
                        from_readonly_slice: false,
                    }],
                );
            }
            MakeClosure { captures, .. } => {
                for (place, cap_is_var) in captures {
                    if let TypedPlaceRoot::Var { id, is_global } = place.root {
                        let p = PlacePath {
                            root: (id, is_global),
                            steps: Vec::new(),
                        };
                        let min_depth = self.root_depth(p.root);
                        union_into(
                            &mut origins,
                            [BorrowOrigin {
                                path: Some(p),
                                from_call: None,
                                incoming_param: None,
                                min_depth,
                                exclusive: *cap_is_var,
                                from_readonly_slice: false,
                            }],
                        );
                    }
                }
            }
            IfaceCall { receiver, args, .. }
            | ClosureCall {
                callee: receiver,
                args,
                ..
            } => {
                add(receiver);
                args.iter().for_each(add);
            }
            MakeSlice { elems: args, .. }
            | Call { args, .. }
            | VecLit { elems: args, .. }
            | ListOp { args, .. } => args.iter().for_each(add),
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
            | SpreadSlice { source: value, .. }
            | SliceIndex { slice: value, .. }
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
        if let Some(call) = BorrowCall::from_expr(expr) {
            origins.push(BorrowOrigin {
                path: None,
                from_call: Some(call),
                incoming_param: None,
                exclusive: !matches!(expr.ty, Type::IfaceView(_, false)),
                from_readonly_slice: false,
                min_depth: 0,
            });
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
        self.record_global_call(&typed);
        if consume && !matches!(hint, Some(Type::IfaceView(_, false))) {
            self.check_view_copy(&typed)?;
        }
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
                op:
                    ListOp::Push
                    | ListOp::TryPush
                    | ListOp::Insert
                    | ListOp::ExtendMove
                    | ListOp::ExtendCopy,
                args,
                ..
            } => {
                let val_idx = if matches!(
                    typed.kind,
                    TypedExprKind::ListOp {
                        op: ListOp::Insert,
                        ..
                    }
                ) {
                    2
                } else {
                    1
                };
                if self.checker.types.contains_iface_view(args[val_idx].ty) {
                    let receiver = self.extract_path_from_typed_expr(&args[0]);
                    let origins = self.expr_origins(&args[val_idx]);
                    if receiver.as_ref().is_some_and(|recv| {
                        origins
                            .iter()
                            .any(|o| o.path.as_ref().is_some_and(|p| paths_overlap(p, recv)))
                    }) {
                        return Err(CompileError::new(
                            args[val_idx].span,
                            "cannot grow a list while borrowing its storage",
                        ));
                    }
                    self.store_origins(receiver, true, origins, args[val_idx].span)?;
                }
            }
            TypedExprKind::ListOp {
                op: ListOp::Clear,
                args,
                ..
            } => {
                if let Some(path) = self.extract_path_from_typed_expr(&args[0]) {
                    self.store_origins(Some(path), false, Vec::new(), typed.span)?;
                }
            }
            TypedExprKind::Try {
                expr: source,
                err_ty,
                ..
            } => {
                if self.checker.types.contains_iface_view(*err_ty) {
                    let origins = self.expr_origins(source);
                    self.validate_escape(&origins, 1, source.span)?;
                    self.record_global_return(&origins);
                    self.record_exit_var_param_clears(Some(source.as_ref()));
                } else {
                    self.record_exit_var_param_clears(None);
                }
            }
            _ => {}
        }
        if self.checker.types.contains_iface_view(typed.ty) {
            let origins = self.derive_origins(&typed);
            self.expr_borrows
                .last_borrows
                .insert((typed.span.start, typed.span.end, typed.ty), origins);
        }
        Ok(typed)
    }
}
