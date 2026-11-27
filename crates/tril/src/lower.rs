//! Lowers Typed HIR into Place-based TCIM-MIR (§7, P3-A1 scalar subset).

use std::collections::{HashMap, HashSet};

use btvm::btf::DecodedFloat;

use crate::ast::BinaryOp;
use crate::hir::*;
use crate::mir::*;
use crate::types::Type;

pub fn lower_program(prog: &TypedProgram) -> MirProgram {
    let mut globals = Vec::with_capacity(prog.globals.len());
    for g in &prog.globals {
        globals.push(MirGlobal {
            name: g.name.clone(),
            ty: g.ty,
        });
    }

    let global_is_var: Vec<bool> = prog.globals.iter().map(|g| g.is_var).collect();

    let mut mir_funcs =
        Vec::with_capacity(prog.funcs.len() + usize::from(!prog.globals.is_empty()));
    let func_ios: Vec<(Type, Vec<Type>)> = prog
        .funcs
        .iter()
        .map(|f| {
            (
                f.return_type,
                f.params.iter().map(|pid| f.locals[pid.0].ty).collect(),
            )
        })
        .collect();

    for f in &prog.funcs {
        mir_funcs.push(lower_func(f, &func_ios, &globals, &global_is_var));
    }

    if !prog.globals.is_empty() {
        let init_id = FuncId(mir_funcs.len());
        mir_funcs.push(lower_global_init(
            init_id,
            prog,
            &func_ios,
            &globals,
            &global_is_var,
        ));
    }

    MirProgram {
        globals,
        funcs: mir_funcs,
        main_id: prog.main_id,
    }
}

fn compute_io_layout(ret_ty: Type, param_tys: &[Type]) -> (Vec<(Type, i64)>, i64) {
    let mut off = 54 + i64::from(ret_ty.width_trits());
    let mut params = Vec::with_capacity(param_tys.len());
    for &pty in param_tys {
        params.push((pty, off));
        off += i64::from(pty.width_trits());
    }
    (params, off)
}

fn lower_global_init(
    id: FuncId,
    prog: &TypedProgram,
    func_ios: &[(Type, Vec<Type>)],
    globals: &[MirGlobal],
    global_is_var: &[bool],
) -> MirFunc {
    let mut ctx = LowerCtx {
        func_ios,
        globals,
        global_is_var,
        param_index: HashMap::new(),
        local_places: HashMap::new(),
        local_is_var: HashMap::new(),
        temp_locals: HashSet::new(),
        locals: Vec::new(),
        locals_trits: 0,
        blocks: vec![BasicBlock {
            id: BlockId(0),
            stmts: Vec::new(),
            term: MirTerm::Return,
        }],
        cur_bb: BlockId(0),
        terminated: false,
        loop_stack: Vec::new(),
        temp_counter: 0,
    };

    for (idx, g) in prog.globals.iter().enumerate() {
        if let Some(init) = &g.init {
            let dst = Place::global(idx, g.ty);
            let res = ctx.lower_expr(init, Some(dst));
            if res != dst {
                ctx.emit(MirStmt::Copy { dst, src: res });
            }
        }
    }
    ctx.set_term(MirTerm::Return);

    MirFunc {
        id,
        symbol: "__init_globals".to_string(),
        params: Vec::new(),
        return_type: Type::Unit,
        io_size: 54,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
    }
}

fn lower_func(
    f: &TypedFunc,
    func_ios: &[(Type, Vec<Type>)],
    globals: &[MirGlobal],
    global_is_var: &[bool],
) -> MirFunc {
    let param_tys: Vec<Type> = f.params.iter().map(|pid| f.locals[pid.0].ty).collect();
    let (params, io_size) = compute_io_layout(f.return_type, &param_tys);

    let mut ctx = LowerCtx {
        func_ios,
        globals,
        global_is_var,
        param_index: HashMap::new(),
        local_places: HashMap::new(),
        local_is_var: HashMap::new(),
        temp_locals: HashSet::new(),
        locals: Vec::new(),
        locals_trits: 0,
        blocks: vec![BasicBlock {
            id: BlockId(0),
            stmts: Vec::new(),
            term: MirTerm::Return,
        }],
        cur_bb: BlockId(0),
        terminated: false,
        loop_stack: Vec::new(),
        temp_counter: 0,
    };

    for (i, pid) in f.params.iter().enumerate() {
        ctx.param_index.insert(*pid, i);
    }
    for v in &f.locals {
        if !v.is_param {
            let p = ctx.alloc_local(v.name.clone(), v.ty);
            if let PlaceRoot::Local(lid) = p.root {
                ctx.local_is_var.insert(lid, v.is_var);
            }
            ctx.local_places.insert(v.id, p);
        }
    }

    ctx.lower_block(&f.body);
    if !ctx.terminated {
        ctx.set_term(MirTerm::Return);
    }

    MirFunc {
        id: f.id,
        symbol: f.symbol.clone(),
        params,
        return_type: f.return_type,
        io_size,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
    }
}

struct LowerCtx<'a> {
    func_ios: &'a [(Type, Vec<Type>)],
    globals: &'a [MirGlobal],
    global_is_var: &'a [bool],
    param_index: HashMap<VarId, usize>,
    local_places: HashMap<VarId, Place>,
    local_is_var: HashMap<LocalId, bool>,
    temp_locals: HashSet<LocalId>,
    locals: Vec<MirLocal>,
    locals_trits: i64,
    blocks: Vec<BasicBlock>,
    cur_bb: BlockId,
    terminated: bool,
    loop_stack: Vec<(BlockId, BlockId)>,
    temp_counter: usize,
}

impl<'a> LowerCtx<'a> {
    fn alloc_local(&mut self, name: String, ty: Type) -> Place {
        let w = i64::from(ty.width_trits());
        assert!(w > 0);
        self.locals_trits += w;
        let id = LocalId(self.locals.len());
        self.locals.push(MirLocal {
            id,
            name,
            ty,
            fp_neg_offset: self.locals_trits,
        });
        Place::local(id, ty)
    }

    fn new_temp(&mut self, ty: Type) -> Place {
        let idx = self.temp_counter;
        self.temp_counter += 1;
        let p = self.alloc_local(format!("__t{idx}"), ty);
        if let PlaceRoot::Local(lid) = p.root {
            self.local_is_var.insert(lid, false);
            self.temp_locals.insert(lid);
        }
        p
    }

    fn is_temp_place(&self, place: Place) -> bool {
        matches!(place.root, PlaceRoot::Local(lid) if self.temp_locals.contains(&lid))
    }

    fn new_block(&mut self) -> BlockId {
        let id = BlockId(self.blocks.len());
        self.blocks.push(BasicBlock {
            id,
            stmts: Vec::new(),
            term: MirTerm::Return,
        });
        id
    }

    fn switch_to(&mut self, bb: BlockId) {
        self.cur_bb = bb;
        self.terminated = false;
    }

    fn emit(&mut self, stmt: MirStmt) {
        if !self.terminated {
            self.blocks[self.cur_bb.0].stmts.push(stmt);
        }
    }

    fn set_term(&mut self, term: MirTerm) {
        if !self.terminated {
            self.blocks[self.cur_bb.0].term = term;
            self.terminated = true;
        }
    }

    fn var_place(&self, id: VarId, is_global: bool, ty: Type) -> Place {
        if is_global {
            Place::global(id.0, self.globals[id.0].ty)
        } else if let Some(&pidx) = self.param_index.get(&id) {
            Place::param(pidx, ty)
        } else {
            self.local_places[&id]
        }
    }

    fn lower_block(&mut self, block: &TypedBlock) {
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
    }

    fn lower_stmt(&mut self, stmt: &TypedStmt) {
        match stmt {
            TypedStmt::Assign {
                target,
                is_global,
                value,
            } => {
                let dst = self.var_place(*target, *is_global, value.ty);
                let res = self.lower_expr(value, Some(dst));
                if res != dst {
                    self.emit(MirStmt::Copy { dst, src: res });
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                let c = self.lower_expr(cond, None);
                let then_bb = self.new_block();
                let else_bb = self.new_block();
                let join_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: then_bb,
                    false_bb: if else_block.is_some() {
                        else_bb
                    } else {
                        join_bb
                    },
                });

                self.switch_to(then_bb);
                self.lower_block(then_block);
                let then_falls = !self.terminated;
                if then_falls {
                    self.set_term(MirTerm::Goto(join_bb));
                }

                let mut else_falls = else_block.is_none();
                if let Some(eb) = else_block {
                    self.switch_to(else_bb);
                    self.lower_block(eb);
                    if !self.terminated {
                        else_falls = true;
                        self.set_term(MirTerm::Goto(join_bb));
                    }
                }

                if then_falls || else_falls {
                    self.switch_to(join_bb);
                } else {
                    self.terminated = true;
                }
            }
            TypedStmt::While { cond, body } => {
                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let exit_bb = self.new_block();
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                let c = self.lower_expr(cond, None);
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: body_bb,
                    false_bb: exit_bb,
                });

                self.loop_stack.push((cond_bb, exit_bb));
                self.switch_to(body_bb);
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(cond_bb));
                }
                self.loop_stack.pop();

                self.switch_to(exit_bb);
            }
            TypedStmt::Loop { body } => {
                let body_bb = self.new_block();
                let exit_bb = self.new_block();
                self.set_term(MirTerm::Goto(body_bb));

                self.loop_stack.push((body_bb, exit_bb));
                self.switch_to(body_bb);
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(body_bb));
                }
                self.loop_stack.pop();

                self.switch_to(exit_bb);
            }
            TypedStmt::Break => {
                let &(_, break_bb) = self.loop_stack.last().expect("checked loop");
                self.set_term(MirTerm::Goto(break_bb));
            }
            TypedStmt::Continue => {
                let &(cont_bb, _) = self.loop_stack.last().expect("checked loop");
                self.set_term(MirTerm::Goto(cont_bb));
            }
            TypedStmt::Return { value } => {
                if let Some(expr) = value {
                    let dst = Place::return_slot(expr.ty);
                    let res = self.lower_expr(expr, Some(dst));
                    if res != dst {
                        self.emit(MirStmt::Copy { dst, src: res });
                    }
                }
                self.set_term(MirTerm::Return);
            }
            TypedStmt::Match { scrutinee, arms } => {
                self.lower_match(scrutinee, arms, None);
            }
            TypedStmt::Expr(expr) => {
                self.lower_expr(expr, None);
            }
        }
    }

    fn lower_match(
        &mut self,
        scrutinee: &TypedExpr,
        arms: &[TypedMatchArm],
        expr_dst: Option<Place>,
    ) {
        let scr = self.lower_expr(scrutinee, None);
        let neg_bb = self.new_block();
        let zero_bb = self.new_block();
        let pos_bb = self.new_block();
        let join_bb = self.new_block();

        let pick_arm = |val: i8| -> &TypedMatchArm {
            arms.iter()
                .find(|a| a.pattern == Some(val) || a.pattern.is_none())
                .expect("exhaustive match")
        };

        self.set_term(MirTerm::BranchTrit {
            scrutinee: scr,
            neg_bb,
            zero_bb,
            pos_bb,
        });

        let mut any_falls = false;
        for (bb, arm) in [
            (neg_bb, pick_arm(-1)),
            (zero_bb, pick_arm(0)),
            (pos_bb, pick_arm(1)),
        ] {
            self.switch_to(bb);
            self.lower_block(&arm.body);
            if let (Some(dst), Some(res_expr)) = (expr_dst, &arm.result) {
                let r = self.lower_expr(res_expr, Some(dst));
                if r != dst {
                    self.emit(MirStmt::Copy { dst, src: r });
                }
            }
            if !self.terminated {
                any_falls = true;
                self.set_term(MirTerm::Goto(join_bb));
            }
        }

        if any_falls {
            self.switch_to(join_bb);
        } else {
            self.terminated = true;
        }
    }

    fn expr_may_read_place(&self, expr: &TypedExpr, place: Place) -> bool {
        match &expr.kind {
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_) => false,
            TypedExprKind::Var { id, is_global } => {
                self.var_place(*id, *is_global, expr.ty) == place
            }
            TypedExprKind::Unary { expr: inner, .. } | TypedExprKind::Cast { expr: inner, .. } => {
                self.expr_may_read_place(inner, place)
            }
            TypedExprKind::Binary { lhs, rhs, .. } => {
                self.expr_may_read_place(lhs, place) || self.expr_may_read_place(rhs, place)
            }
            TypedExprKind::Call { args, .. } => {
                matches!(place.root, PlaceRoot::Global(_))
                    || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                self.expr_may_read_place(cond, place)
                    || block_may_read_place(self, then_block, place)
                    || self.expr_may_read_place(then_val, place)
                    || block_may_read_place(self, else_block, place)
                    || self.expr_may_read_place(else_val, place)
            }
            TypedExprKind::MatchExpr { scrutinee, arms } => {
                self.expr_may_read_place(scrutinee, place)
                    || arms.iter().any(|a| {
                        block_may_read_place(self, &a.body, place)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_may_read_place(r, place))
                    })
            }
        }
    }

    fn expr_may_mutate_place(&self, expr: &TypedExpr, place: Place) -> bool {
        match place.root {
            PlaceRoot::Global(idx) if !self.global_is_var[idx] => return false,
            PlaceRoot::Local(lid) if !self.local_is_var.get(&lid).copied().unwrap_or(false) => {
                return false
            }
            PlaceRoot::Param(_) | PlaceRoot::ReturnSlot => return false,
            PlaceRoot::Global(_) | PlaceRoot::Local(_) => {}
        }
        match &expr.kind {
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::Var { .. } => false,
            TypedExprKind::Unary { expr: inner, .. } | TypedExprKind::Cast { expr: inner, .. } => {
                self.expr_may_mutate_place(inner, place)
            }
            TypedExprKind::Binary { lhs, rhs, .. } => {
                self.expr_may_mutate_place(lhs, place) || self.expr_may_mutate_place(rhs, place)
            }
            TypedExprKind::Call { args, .. } => {
                matches!(place.root, PlaceRoot::Global(_))
                    || args.iter().any(|a| self.expr_may_mutate_place(a, place))
            }
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                self.expr_may_mutate_place(cond, place)
                    || block_may_mutate_place(self, then_block, place)
                    || self.expr_may_mutate_place(then_val, place)
                    || block_may_mutate_place(self, else_block, place)
                    || self.expr_may_mutate_place(else_val, place)
            }
            TypedExprKind::MatchExpr { scrutinee, arms } => {
                self.expr_may_mutate_place(scrutinee, place)
                    || arms.iter().any(|a| {
                        block_may_mutate_place(self, &a.body, place)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_may_mutate_place(r, place))
                    })
            }
        }
    }

    fn expr_has_control_or_side_effects(&self, expr: &TypedExpr) -> bool {
        match &expr.kind {
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::Var { .. } => false,
            TypedExprKind::Unary { expr: inner, .. } | TypedExprKind::Cast { expr: inner, .. } => {
                self.expr_has_control_or_side_effects(inner)
            }
            TypedExprKind::Binary { lhs, rhs, .. } => {
                self.expr_has_control_or_side_effects(lhs)
                    || self.expr_has_control_or_side_effects(rhs)
            }
            TypedExprKind::Call { .. } => true,
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                self.expr_has_control_or_side_effects(cond)
                    || block_has_control_or_side_effects(self, then_block)
                    || self.expr_has_control_or_side_effects(then_val)
                    || block_has_control_or_side_effects(self, else_block)
                    || self.expr_has_control_or_side_effects(else_val)
            }
            TypedExprKind::MatchExpr { scrutinee, arms } => {
                self.expr_has_control_or_side_effects(scrutinee)
                    || arms.iter().any(|a| {
                        block_has_control_or_side_effects(self, &a.body)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_has_control_or_side_effects(r))
                    })
            }
        }
    }

    fn alloc_dst(&mut self, dst: Option<Place>, ty: Type) -> Place {
        match dst {
            Some(d) => d,
            None => self.new_temp(ty),
        }
    }

    fn lower_expr(&mut self, expr: &TypedExpr, dst: Option<Place>) -> Place {
        let need_place = expr.ty != Type::Unit;

        match &expr.kind {
            TypedExprKind::IntConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstInt { dst: d, value: *v });
                d
            }
            TypedExprKind::TritConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstTrit { dst: d, value: *v });
                d
            }
            TypedExprKind::BoolConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstBool { dst: d, value: *v });
                d
            }
            TypedExprKind::FloatConst(v) => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstFloat { dst: d, value: *v });
                d
            }
            TypedExprKind::Var { id, is_global } => {
                let src = self.var_place(*id, *is_global, expr.ty);
                if let Some(d) = dst {
                    if d != src {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
            TypedExprKind::Unary { op, expr: inner } => {
                let d = self.alloc_dst(dst, expr.ty);
                let inner_dst =
                    if !self.is_temp_place(d) && self.expr_has_control_or_side_effects(inner) {
                        None
                    } else {
                        Some(d)
                    };
                let src = self.lower_expr(inner, inner_dst);
                self.emit(MirStmt::Unary {
                    dst: d,
                    op: *op,
                    src,
                });
                d
            }
            TypedExprKind::Binary { op, lhs, rhs } => {
                if *op == BinaryOp::BoolAnd || *op == BinaryOp::BoolOr {
                    let d = self.alloc_dst(dst, expr.ty);
                    // Short-circuit: evaluate LHS into temp if RHS or join might overwrite `d`.
                    let l_place = self.lower_expr(lhs, None);
                    let short_bb = self.new_block();
                    let rhs_bb = self.new_block();
                    let join_bb = self.new_block();
                    if *op == BinaryOp::BoolAnd {
                        self.set_term(MirTerm::BranchBool {
                            cond: l_place,
                            true_bb: rhs_bb,
                            false_bb: short_bb,
                        });
                        self.switch_to(short_bb);
                        self.emit(MirStmt::ConstBool {
                            dst: d,
                            value: false,
                        });
                        self.set_term(MirTerm::Goto(join_bb));
                    } else {
                        self.set_term(MirTerm::BranchBool {
                            cond: l_place,
                            true_bb: short_bb,
                            false_bb: rhs_bb,
                        });
                        self.switch_to(short_bb);
                        self.emit(MirStmt::ConstBool {
                            dst: d,
                            value: true,
                        });
                        self.set_term(MirTerm::Goto(join_bb));
                    }
                    self.switch_to(rhs_bb);
                    let r_place = self.lower_expr(rhs, Some(d));
                    if r_place != d {
                        self.emit(MirStmt::Copy {
                            dst: d,
                            src: r_place,
                        });
                    }
                    self.set_term(MirTerm::Goto(join_bb));
                    self.switch_to(join_bb);
                    return d;
                }

                let d = self.alloc_dst(dst, expr.ty);
                let rhs_has_effects = self.expr_has_control_or_side_effects(rhs);
                let safe_d_target = self.is_temp_place(d) || !rhs_has_effects;
                // Destination propagation: reuse `d` for `lhs` ONLY if `rhs` cannot read `d`
                // and cannot abort/side-effect before `d` should be written.
                let l_dst = if safe_d_target
                    && !self.expr_may_read_place(rhs, d)
                    && lhs.ty == d.ty
                    && !matches!(lhs.kind, TypedExprKind::Var { .. })
                {
                    Some(d)
                } else {
                    None
                };
                let mut l = self.lower_expr(lhs, l_dst);
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r_dst = if safe_d_target
                    && rhs.ty == d.ty
                    && l != d
                    && !matches!(rhs.kind, TypedExprKind::Var { .. })
                {
                    Some(d)
                } else {
                    None
                };
                let r = self.lower_expr(rhs, r_dst);
                self.emit(MirStmt::Binary {
                    dst: d,
                    op: *op,
                    lhs: l,
                    rhs: r,
                });
                d
            }
            TypedExprKind::Cast {
                kind: _,
                expr: inner,
                from_ty,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                let to_ty = expr.ty;
                if *from_ty == to_ty {
                    let inner_dst =
                        if !self.is_temp_place(d) && self.expr_has_control_or_side_effects(inner) {
                            None
                        } else {
                            Some(d)
                        };
                    let s = self.lower_expr(inner, inner_dst);
                    if s != d {
                        self.emit(MirStmt::Copy { dst: d, src: s });
                    }
                    return d;
                }
                let src = self.lower_expr(inner, None);
                if *from_ty == Type::Bool && to_ty == Type::Trit {
                    self.emit(MirStmt::BoolToTrit { dst: d, src });
                } else if from_ty.is_int() && to_ty.is_int() {
                    if to_ty.width_trits() > from_ty.width_trits() {
                        self.emit(MirStmt::WidenInt { dst: d, src });
                    } else {
                        self.emit(MirStmt::NarrowInt { dst: d, src });
                    }
                } else if from_ty.is_int() && to_ty.is_float() {
                    self.emit(MirStmt::IntToFloat { dst: d, src });
                } else if from_ty.is_float() && to_ty.is_int() {
                    self.emit(MirStmt::FloatToInt { dst: d, src });
                } else if from_ty.is_float() && to_ty.is_float() {
                    self.emit(MirStmt::FloatCvt { dst: d, src });
                } else {
                    unreachable!("checked cast")
                }
                d
            }
            TypedExprKind::Call { func, args } => {
                let mut arg_places = Vec::with_capacity(args.len());
                for (i, arg) in args.iter().enumerate() {
                    let mut p = self.lower_expr(arg, None);
                    if args[i + 1..]
                        .iter()
                        .any(|later| self.expr_may_mutate_place(later, p))
                    {
                        let pinned = self.new_temp(p.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: p,
                        });
                        p = pinned;
                    }
                    arg_places.push(p);
                }
                let ret_ty = self.func_ios[func.0].0;
                let call_dst = if ret_ty == Type::Unit {
                    None
                } else if need_place {
                    Some(self.alloc_dst(dst, expr.ty))
                } else {
                    None
                };
                self.emit(MirStmt::Call {
                    dst: call_dst,
                    func: *func,
                    args: arg_places,
                });
                call_dst.unwrap_or(Place::return_slot(Type::Unit))
            }
            TypedExprKind::IfExpr {
                cond,
                then_block,
                then_val,
                else_block,
                else_val,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                let c = self.lower_expr(cond, None);
                let then_bb = self.new_block();
                let else_bb = self.new_block();
                let join_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: then_bb,
                    false_bb: else_bb,
                });

                self.switch_to(then_bb);
                self.lower_block(then_block);
                let tv = self.lower_expr(then_val, Some(d));
                if tv != d {
                    self.emit(MirStmt::Copy { dst: d, src: tv });
                }
                self.set_term(MirTerm::Goto(join_bb));

                self.switch_to(else_bb);
                self.lower_block(else_block);
                let ev = self.lower_expr(else_val, Some(d));
                if ev != d {
                    self.emit(MirStmt::Copy { dst: d, src: ev });
                }
                self.set_term(MirTerm::Goto(join_bb));

                self.switch_to(join_bb);
                d
            }
            TypedExprKind::MatchExpr { scrutinee, arms } => {
                let d = self.alloc_dst(dst, expr.ty);
                self.lower_match(scrutinee, arms, Some(d));
                d
            }
        }
    }
}

fn block_may_read_place(ctx: &LowerCtx<'_>, block: &TypedBlock, place: Place) -> bool {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { value, .. } | TypedStmt::Expr(value) => {
                if ctx.expr_may_read_place(value, place) {
                    return true;
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if ctx.expr_may_read_place(cond, place)
                    || block_may_read_place(ctx, then_block, place)
                    || else_block
                        .as_ref()
                        .is_some_and(|eb| block_may_read_place(ctx, eb, place))
                {
                    return true;
                }
            }
            TypedStmt::While { cond, body } => {
                if ctx.expr_may_read_place(cond, place) || block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::Loop { body } => {
                if block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::Match { scrutinee, arms } => {
                if ctx.expr_may_read_place(scrutinee, place)
                    || arms
                        .iter()
                        .any(|a| block_may_read_place(ctx, &a.body, place))
                {
                    return true;
                }
            }
            TypedStmt::Return { value: Some(v) } => {
                if ctx.expr_may_read_place(v, place) {
                    return true;
                }
            }
            TypedStmt::Break | TypedStmt::Continue | TypedStmt::Return { value: None } => {}
        }
    }
    false
}

fn block_may_mutate_place(ctx: &LowerCtx<'_>, block: &TypedBlock, place: Place) -> bool {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign {
                target,
                is_global,
                value,
            } => {
                if ctx.var_place(*target, *is_global, value.ty) == place
                    || ctx.expr_may_mutate_place(value, place)
                {
                    return true;
                }
            }
            TypedStmt::Expr(value) => {
                if ctx.expr_may_mutate_place(value, place) {
                    return true;
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if ctx.expr_may_mutate_place(cond, place)
                    || block_may_mutate_place(ctx, then_block, place)
                    || else_block
                        .as_ref()
                        .is_some_and(|eb| block_may_mutate_place(ctx, eb, place))
                {
                    return true;
                }
            }
            TypedStmt::While { cond, body } => {
                if ctx.expr_may_mutate_place(cond, place)
                    || block_may_mutate_place(ctx, body, place)
                {
                    return true;
                }
            }
            TypedStmt::Loop { body } => {
                if block_may_mutate_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::Match { scrutinee, arms } => {
                if ctx.expr_may_mutate_place(scrutinee, place)
                    || arms
                        .iter()
                        .any(|a| block_may_mutate_place(ctx, &a.body, place))
                {
                    return true;
                }
            }
            TypedStmt::Return { value: Some(v) } => {
                if ctx.expr_may_mutate_place(v, place) {
                    return true;
                }
            }
            TypedStmt::Break | TypedStmt::Continue | TypedStmt::Return { value: None } => {}
        }
    }
    false
}

fn block_has_control_or_side_effects(ctx: &LowerCtx<'_>, block: &TypedBlock) -> bool {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { .. }
            | TypedStmt::Return { .. }
            | TypedStmt::Break
            | TypedStmt::Continue => return true,
            TypedStmt::Expr(value) => {
                if ctx.expr_has_control_or_side_effects(value) {
                    return true;
                }
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                if ctx.expr_has_control_or_side_effects(cond)
                    || block_has_control_or_side_effects(ctx, then_block)
                    || else_block
                        .as_ref()
                        .is_some_and(|eb| block_has_control_or_side_effects(ctx, eb))
                {
                    return true;
                }
            }
            TypedStmt::While { cond, body } => {
                if ctx.expr_has_control_or_side_effects(cond)
                    || block_has_control_or_side_effects(ctx, body)
                {
                    return true;
                }
            }
            TypedStmt::Loop { body } => {
                if block_has_control_or_side_effects(ctx, body) {
                    return true;
                }
            }
            TypedStmt::Match { scrutinee, arms } => {
                if ctx.expr_has_control_or_side_effects(scrutinee)
                    || arms
                        .iter()
                        .any(|a| block_has_control_or_side_effects(ctx, &a.body))
                {
                    return true;
                }
            }
        }
    }
    false
}

#[allow(dead_code)]
fn _unused(_: DecodedFloat) {}
