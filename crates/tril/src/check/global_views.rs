//! Symbolic callee origins travel with ordinary lexical borrow facts. Once all vtables
//! and monomorphizations exist, resolve the return equations and check delayed accesses.
use super::borrows::BorrowOrigin;
use super::*;
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BorrowCall {
    Direct(FuncId),
    Dynamic(IfaceId, usize),
}

impl BorrowCall {
    pub(super) fn from_expr(expr: &TypedExpr) -> Option<Self> {
        match &expr.kind {
            TypedExprKind::Call { func, .. } => Some(Self::Direct(*func)),
            TypedExprKind::IfaceCall {
                iface_id,
                method_idx,
                ..
            } => Some(Self::Dynamic(*iface_id, *method_idx)),
            _ => None,
        }
    }

    pub(super) fn targets(self, types: &TypeRegistry) -> impl Iterator<Item = FuncId> + '_ {
        let (direct, dynamic) = match self {
            Self::Direct(id) => (Some(id), None),
            Self::Dynamic(iface, slot) => (None, Some((iface, slot))),
        };
        direct
            .into_iter()
            .chain(dynamic.into_iter().flat_map(|(iface, slot)| {
                types
                    .vtables
                    .iter()
                    .filter(move |v| v.iface_id == iface)
                    .map(move |v| FuncId(v.methods[slot]))
            }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GlobalSource {
    Root(VarId, bool),
    Returned(BorrowCall, bool),
}

impl GlobalSource {
    fn from_origin(origin: &BorrowOrigin) -> Option<Self> {
        if let Some(call) = origin.from_call {
            return Some(Self::Returned(call, origin.exclusive));
        }
        let path = origin.path.as_ref()?;
        path.root
            .1
            .then_some(Self::Root(path.root.0, origin.exclusive))
    }

    fn visit(
        self,
        types: &TypeRegistry,
        returns: &[HashSet<(VarId, bool)>],
        mut visit: impl FnMut(VarId, bool),
    ) {
        match self {
            Self::Root(id, exclusive) => visit(id, exclusive),
            Self::Returned(call, exclusive) => {
                for id in call.targets(types) {
                    for &(root, mutable) in &returns[id.0] {
                        visit(root, mutable && exclusive);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Place(VarId, bool),
    Call(BorrowCall),
    StoreLocal,
}

#[derive(Default)]
pub(super) struct GlobalViewChecks {
    returns: HashMap<FuncId, Vec<GlobalSource>>,
    accesses: RefCell<Vec<(GlobalSource, Access, Span)>>,
}

impl GlobalViewChecks {
    pub(super) fn verify(
        self,
        count: usize,
        types: &TypeRegistry,
        globals: &[TypedGlobal],
        reads: &[HashSet<VarId>],
        writes: &[HashSet<VarId>],
    ) -> Result<(), CompileError> {
        let mut resolved = vec![HashSet::new(); count];
        loop {
            let mut changed = false;
            for (func, sources) in &self.returns {
                let mut discovered = HashSet::new();
                for &source in sources {
                    source.visit(types, &resolved, |id, exclusive| {
                        discovered.insert((id, exclusive));
                    });
                }
                let summary = &mut resolved[func.0];
                let previous = summary.len();
                summary.extend(discovered);
                changed |= previous != summary.len();
            }
            if !changed {
                break;
            }
        }

        for (source, access, span) in self.accesses.into_inner() {
            let mut conflict: Option<VarId> = None;
            source.visit(types, &resolved, |gid, exclusive| {
                if !globals[gid.0].is_var {
                    return;
                }
                let collides = match access {
                    Access::Place(id, write) => id == gid && (write || exclusive),
                    Access::Call(call) => call.targets(types).any(|f| {
                        writes[f.0].contains(&gid) || (exclusive && reads[f.0].contains(&gid))
                    }),
                    Access::StoreLocal => true,
                };
                if collides && conflict.is_none_or(|previous| gid.0 < previous.0) {
                    conflict = Some(gid);
                }
            });
            if let Some(gid) = conflict {
                let name = &globals[gid.0].name;
                let message = if access == Access::StoreLocal {
                    format!("interface borrow escapes into returned global '{name}'")
                } else {
                    format!("cannot access global '{name}' while borrowed by a live interface view")
                };
                return Err(CompileError::new(span, message));
            }
        }
        Ok(())
    }
}

impl FnChecker<'_, '_> {
    pub(super) fn record_global_return(&mut self, origins: &[BorrowOrigin]) {
        for source in origins.iter().filter_map(GlobalSource::from_origin) {
            if !self.expr_borrows.returned_globals.contains(&source) {
                self.expr_borrows.returned_globals.push(source);
            }
        }
    }

    pub(super) fn finish_global_returns(&mut self, id: FuncId) {
        let sources = std::mem::take(&mut self.expr_borrows.returned_globals);
        if !sources.is_empty() {
            self.checker
                .global_view_checks
                .returns
                .entry(id)
                .or_default()
                .extend(sources);
        }
    }

    fn live_global_sources(&self) -> impl Iterator<Item = GlobalSource> + '_ {
        self.live_view_origins()
            .filter_map(GlobalSource::from_origin)
            .chain(self.active_borrows.iter().filter_map(|b| match &b.source {
                ActiveSource::Returned(call) => Some(GlobalSource::Returned(*call, b.exclusive)),
                ActiveSource::Place(p) if p.root.1 => {
                    Some(GlobalSource::Root(p.root.0, b.exclusive))
                }
                _ => None,
            }))
    }

    pub(super) fn record_global_access(&self, path: &PlacePath, write: bool, span: Span) {
        let (id, global) = path.root;
        if !global || !self.checker.globals[id.0].is_var {
            return;
        }
        let mut sites = self.checker.global_view_checks.accesses.borrow_mut();
        for source in self.live_global_sources() {
            // Concrete paths were compared projection by projection in the lexical checker.
            if let GlobalSource::Returned(_, exclusive) = source {
                if write || exclusive {
                    sites.push((source, Access::Place(path.root.0, write), span));
                }
            }
        }
    }

    #[inline(never)]
    pub(super) fn record_global_call(&self, expr: &TypedExpr) {
        let (call, receiver, args) = match &expr.kind {
            TypedExprKind::Call { func, args } => {
                (BorrowCall::Direct(*func), None, args.as_slice())
            }
            TypedExprKind::IfaceCall {
                iface_id,
                method_idx,
                receiver,
                args,
            } => (
                BorrowCall::Dynamic(*iface_id, *method_idx),
                Some(receiver.as_ref()),
                args.as_slice(),
            ),
            TypedExprKind::Try {
                convert_err: Some(func),
                expr,
                ..
            } => (BorrowCall::Direct(*func), Some(expr.as_ref()), &[][..]),
            _ => return,
        };
        self.record_call_sources(call, receiver.into_iter().chain(args), expr.span);
    }

    #[inline(never)]
    pub(super) fn record_call_sources<'e>(
        &self,
        call: BorrowCall,
        args: impl Iterator<Item = &'e TypedExpr>,
        span: Span,
    ) {
        let mut sites = self.checker.global_view_checks.accesses.borrow_mut();
        let arg_origins = args.flat_map(|arg| self.expr_origins(arg));
        for source in self
            .live_global_sources()
            .chain(arg_origins.filter_map(|o| GlobalSource::from_origin(&o)))
        {
            if matches!(source, GlobalSource::Root(id, _) if !self.checker.globals[id.0].is_var) {
                continue;
            }
            sites.push((source, Access::Call(call), span));
        }
    }

    pub(super) fn check_returned_argument_alias(
        &self,
        place: &PlacePath,
        mode: ParamMode,
        origins: &[BorrowOrigin],
        span: Span,
    ) {
        if !place.root.1 {
            return;
        }
        let write = mode != ParamMode::Val;
        let mut sites = self.checker.global_view_checks.accesses.borrow_mut();
        for origin in origins {
            if let Some(call) = origin.from_call {
                sites.push((
                    GlobalSource::Returned(call, origin.exclusive),
                    Access::Place(place.root.0, write),
                    span,
                ));
            }
        }
    }

    pub(super) fn record_returned_global_store(
        &self,
        call: BorrowCall,
        origins: &[BorrowOrigin],
        span: Span,
    ) {
        if origins.iter().any(|o| o.min_depth > 0) {
            self.checker.global_view_checks.accesses.borrow_mut().push((
                GlobalSource::Returned(call, false),
                Access::StoreLocal,
                span,
            ));
        }
    }
}
