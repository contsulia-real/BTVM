//! Lowers Typed HIR into Place-based TCIM-MIR (§6.1, §7, P3-A2).

use std::collections::{HashMap, HashSet};

use crate::ast::BinaryOp;
use crate::hir::*;
use crate::mir::*;
use crate::types::{Type, TypeRegistry};

struct FuncIoInfo {
    return_type: Type,
    has_sret: bool,
    params: Vec<(Type, bool)>, // (type, is_var)
}

pub fn lower_program(prog: &TypedProgram) -> MirProgram {
    let mut globals = Vec::with_capacity(prog.globals.len());
    for g in &prog.globals {
        globals.push(MirGlobal {
            name: g.name.clone(),
            ty: g.ty,
        });
    }
    let global_is_var: Vec<bool> = prog.globals.iter().map(|g| g.is_var).collect();

    let func_ios: Vec<FuncIoInfo> = prog
        .funcs
        .iter()
        .map(|f| FuncIoInfo {
            return_type: f.return_type,
            has_sret: f.return_type.is_composite(),
            params: f
                .params
                .iter()
                .map(|pid| {
                    let v = &f.locals[pid.0];
                    (v.ty, v.is_var)
                })
                .collect(),
        })
        .collect();

    let mut mir_funcs =
        Vec::with_capacity(prog.funcs.len() + usize::from(!prog.globals.is_empty()));
    for f in &prog.funcs {
        mir_funcs.push(lower_func(&prog.types, f, &func_ios, &global_is_var));
    }

    if !prog.globals.is_empty() {
        let init_id = FuncId(mir_funcs.len());
        mir_funcs.push(lower_global_init(
            &prog.types,
            init_id,
            prog,
            &func_ios,
            &global_is_var,
        ));
    }

    MirProgram {
        types: prog.types.clone(),
        globals,
        funcs: mir_funcs,
        main_id: prog.main_id,
    }
}

fn compute_io_layout(
    types: &TypeRegistry,
    ret_ty: Type,
    param_specs: &[(Type, bool)],
) -> (bool, Vec<MirParam>, i64) {
    let has_sret = ret_ty.is_composite();
    let mut off = if has_sret {
        81
    } else {
        54 + i64::from(types.width_trits(ret_ty))
    };
    let mut params = Vec::with_capacity(param_specs.len());
    for &(pty, is_var) in param_specs {
        let is_indirect = is_var || pty.is_composite();
        let slot_w = if is_indirect {
            27
        } else {
            i64::from(types.width_trits(pty))
        };
        params.push(MirParam {
            ty: pty,
            is_indirect,
            fp_offset: off,
        });
        off += slot_w;
    }
    (has_sret, params, off)
}

fn lower_global_init(
    types: &TypeRegistry,
    id: FuncId,
    prog: &TypedProgram,
    func_ios: &[FuncIoInfo],
    global_is_var: &[bool],
) -> MirFunc {
    let mut ctx = LowerCtx {
        types,
        func_ios,
        global_is_var,
        func_ret_ty: Type::Unit,
        param_info: HashMap::new(),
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
        has_sret: false,
        params: Vec::new(),
        return_type: Type::Unit,
        io_size: 54,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
    }
}

fn lower_func(
    types: &TypeRegistry,
    f: &TypedFunc,
    func_ios: &[FuncIoInfo],
    global_is_var: &[bool],
) -> MirFunc {
    let param_specs: Vec<(Type, bool)> = f
        .params
        .iter()
        .map(|pid| {
            let v = &f.locals[pid.0];
            (v.ty, v.is_var)
        })
        .collect();
    let (has_sret, params, io_size) = compute_io_layout(types, f.return_type, &param_specs);

    let mut ctx = LowerCtx {
        types,
        func_ios,
        global_is_var,
        func_ret_ty: f.return_type,
        param_info: HashMap::new(),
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

    for (i, (pid, mp)) in f.params.iter().zip(&params).enumerate() {
        ctx.param_info.insert(*pid, (i, mp.is_indirect));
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
        has_sret,
        params,
        return_type: f.return_type,
        io_size,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
    }
}

struct LowerCtx<'a> {
    types: &'a TypeRegistry,
    func_ios: &'a [FuncIoInfo],
    global_is_var: &'a [bool],
    func_ret_ty: Type,
    param_info: HashMap<VarId, (usize, bool)>,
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
        let w = i64::from(self.types.width_trits(ty));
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
            Place::global(id.0, ty)
        } else if let Some(&(pidx, is_indirect)) = self.param_info.get(&id) {
            if is_indirect {
                Place::indirect_param(pidx, ty)
            } else {
                Place::param(pidx, ty)
            }
        } else {
            Place {
                root: self.local_places[&id].root,
                offset_trits: 0,
                ty,
            }
        }
    }

    fn lower_typed_place(&self, p: &TypedPlace) -> Place {
        let base = self.var_place(p.root, p.is_global, p.ty);
        Place {
            root: base.root,
            offset_trits: i64::from(p.offset_trits),
            ty: p.ty,
        }
    }

    fn try_expr_place(&self, expr: &TypedExpr) -> Option<Place> {
        match &expr.kind {
            TypedExprKind::Var { id, is_global } => Some(self.var_place(*id, *is_global, expr.ty)),
            TypedExprKind::FieldAccess { base, offset_trits } => Some(
                self.try_expr_place(base)?
                    .project(i64::from(*offset_trits), expr.ty),
            ),
            _ => None,
        }
    }

    fn places_may_alias(&self, a: Place, b: Place) -> bool {
        match (a.root, b.root) {
            (r1, r2) if r1 == r2 => {
                let wa = i64::from(self.types.width_trits(a.ty));
                let wb = i64::from(self.types.width_trits(b.ty));
                if wa == 0 || wb == 0 {
                    return false;
                }
                let a_end = a.offset_trits + wa;
                let b_end = b.offset_trits + wb;
                a.offset_trits < b_end && b.offset_trits < a_end
            }
            (
                PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr,
                PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr,
            ) => true,
            _ => false,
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
            TypedStmt::Assign { target, value } => {
                let dst = self.lower_typed_place(target);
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
                    let dst = if self.func_ret_ty.is_composite() {
                        Place::sret_ptr(self.func_ret_ty)
                    } else {
                        Place::return_slot(expr.ty)
                    };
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
        let is_pure_trit = scrutinee.ty == Type::Trit
            && arms
                .iter()
                .all(|a| matches!(a.pattern, TypedPattern::Trit(_) | TypedPattern::Wildcard));

        if is_pure_trit {
            let scr = self.lower_expr(scrutinee, None);
            let neg_bb = self.new_block();
            let zero_bb = self.new_block();
            let pos_bb = self.new_block();
            let join_bb = self.new_block();

            let pick_arm = |val: i8| -> &TypedMatchArm {
                arms.iter()
                    .find(|a| {
                        matches!(a.pattern, TypedPattern::Trit(v) if v == val)
                            || matches!(a.pattern, TypedPattern::Wildcard)
                    })
                    .expect("exhaustive trit match")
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
            return;
        }

        // General match: evaluate scrutinee once (snapshot if predicates might mutate it).
        let mut scr = self.lower_expr(scrutinee, None);
        if !self.is_temp_place(scr)
            && arms
                .iter()
                .any(|a| matches!(a.pattern, TypedPattern::Predicate { .. }))
        {
            let pinned = self.new_temp(scr.ty);
            self.emit(MirStmt::Copy {
                dst: pinned,
                src: scr,
            });
            scr = pinned;
        }

        let arm_bbs: Vec<BlockId> = arms.iter().map(|_| self.new_block()).collect();
        let join_bb = self.new_block();

        for (idx, arm) in arms.iter().enumerate() {
            let is_last = idx + 1 == arms.len();
            let arm_bb = arm_bbs[idx];
            match &arm.pattern {
                TypedPattern::Wildcard => {
                    self.set_term(MirTerm::Goto(arm_bb));
                    break;
                }
                _ if is_last => {
                    self.set_term(MirTerm::Goto(arm_bb));
                }
                TypedPattern::Bool(val) => {
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: scr,
                        true_bb: if *val { arm_bb } else { next_bb },
                        false_bb: if *val { next_bb } else { arm_bb },
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::Trit(v) => {
                    let lit = self.new_temp(Type::Trit);
                    self.emit(MirStmt::ConstTrit {
                        dst: lit,
                        value: *v,
                    });
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: scr,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::Int(v) => {
                    let lit = self.new_temp(scr.ty);
                    self.emit(MirStmt::ConstInt {
                        dst: lit,
                        value: *v,
                    });
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: scr,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::ConstVar { id, is_global, ty } => {
                    let c_place = self.var_place(*id, *is_global, *ty);
                    let (lhs_p, rhs_p) = match (scr.ty, *ty) {
                        (Type::Enum(eid), _) => {
                            let tag_ty = self.types.enums[eid.0].tag_ty;
                            (scr.project(0, tag_ty), c_place.project(0, tag_ty))
                        }
                        (st, ct) if st == ct => (scr, c_place),
                        (st, ct) => {
                            let common = st.unify_numeric(ct).expect("checked match constant type");
                            let l = self.coerce_temp(scr, common);
                            let r = self.coerce_temp(c_place, common);
                            (l, r)
                        }
                    };
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: lhs_p,
                        rhs: rhs_p,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::Predicate { func, widen_to } => {
                    let arg_p = self.coerce_temp(scr, *widen_to);
                    let call_arg = if widen_to.is_composite() {
                        CallArg::ByAddr(arg_p)
                    } else {
                        CallArg::ByValue(arg_p)
                    };
                    let pred_res = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Call {
                        dst: Some(pred_res),
                        func: *func,
                        args: vec![call_arg],
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: pred_res,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                TypedPattern::EnumVariant {
                    enum_id,
                    variant_idx,
                    bindings: _,
                } => {
                    let edef = &self.types.enums[enum_id.0];
                    let tag_ty = edef.tag_ty;
                    let tag_val = edef.variants[*variant_idx].tag_value;
                    let scr_tag = scr.project(0, tag_ty);
                    let lit = self.new_temp(tag_ty);
                    if tag_ty == Type::Trit {
                        self.emit(MirStmt::ConstTrit {
                            dst: lit,
                            value: tag_val as i8,
                        });
                    } else {
                        self.emit(MirStmt::ConstInt {
                            dst: lit,
                            value: tag_val,
                        });
                    }
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: scr_tag,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: arm_bb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
            }
        }

        let mut any_falls = false;
        for (idx, arm) in arms.iter().enumerate() {
            self.switch_to(arm_bbs[idx]);
            if let TypedPattern::EnumVariant { bindings, .. } = &arm.pattern {
                for &(off, bid, bty) in bindings {
                    let dst = self.var_place(bid, false, bty);
                    let src = scr.project(i64::from(off), bty);
                    self.emit(MirStmt::Copy { dst, src });
                }
            }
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

    fn coerce_temp(&mut self, src: Place, target: Type) -> Place {
        if src.ty == target {
            return src;
        }
        let d = self.new_temp(target);
        if src.ty.is_int() && target.is_int() {
            self.emit(MirStmt::WidenInt { dst: d, src });
        } else if src.ty.is_int() && target.is_float() {
            self.emit(MirStmt::IntToFloat { dst: d, src });
        } else if src.ty.is_float() && target.is_float() {
            self.emit(MirStmt::FloatCvt { dst: d, src });
        } else {
            unreachable!("invalid implicit widening in MIR");
        }
        d
    }

    fn pattern_may_read_place(&self, pat: &TypedPattern, place: Place) -> bool {
        match pat {
            TypedPattern::Predicate { .. } => matches!(
                place.root,
                PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
            ),
            TypedPattern::ConstVar { id, is_global, ty } => {
                self.places_may_alias(self.var_place(*id, *is_global, *ty), place)
            }
            TypedPattern::Wildcard
            | TypedPattern::Trit(_)
            | TypedPattern::Bool(_)
            | TypedPattern::Int(_)
            | TypedPattern::EnumVariant { .. } => false,
        }
    }

    fn pattern_may_mutate_place(&self, pat: &TypedPattern, place: Place) -> bool {
        match pat {
            TypedPattern::Predicate { .. } => matches!(
                place.root,
                PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
            ),
            _ => false,
        }
    }

    fn pattern_has_side_effects(pat: &TypedPattern) -> bool {
        matches!(pat, TypedPattern::Predicate { .. })
    }

    fn expr_may_read_place(&self, expr: &TypedExpr, place: Place) -> bool {
        if let Some(ep) = self.try_expr_place(expr) {
            return self.places_may_alias(ep, place);
        }
        match &expr.kind {
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::Var { .. } => false,
            TypedExprKind::FieldAccess { base, .. } => self.expr_may_read_place(base, place),
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_may_read_place(e, place)),
            TypedExprKind::EnumConstruct { args, .. } => {
                args.iter().any(|(_, e)| self.expr_may_read_place(e, place))
            }
            TypedExprKind::Cmp3 { lhs, rhs } | TypedExprKind::Binary { lhs, rhs, .. } => {
                self.expr_may_read_place(lhs, place) || self.expr_may_read_place(rhs, place)
            }
            TypedExprKind::Unary { expr: inner, .. } | TypedExprKind::Cast { expr: inner, .. } => {
                self.expr_may_read_place(inner, place)
            }
            TypedExprKind::Call { args, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
                ) || args.iter().any(|a| self.expr_may_read_place(a, place))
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
                        self.pattern_may_read_place(&a.pattern, place)
                            || block_may_read_place(self, &a.body, place)
                            || a.result
                                .as_ref()
                                .is_some_and(|r| self.expr_may_read_place(r, place))
                    })
            }
        }
    }

    fn place_is_immutable(&self, place: Place) -> bool {
        match place.root {
            PlaceRoot::Global(idx) => !self.global_is_var[idx],
            PlaceRoot::Local(lid) => !self.local_is_var.get(&lid).copied().unwrap_or(false),
            PlaceRoot::Param(_) => true,
            // IndirectParam / SretPtr might alias a mutable global or var caller slot.
            PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr | PlaceRoot::ReturnSlot => false,
        }
    }

    fn expr_may_mutate_place(&self, expr: &TypedExpr, place: Place) -> bool {
        if self.place_is_immutable(place) {
            return false;
        }
        match &expr.kind {
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::Var { .. } => false,
            TypedExprKind::FieldAccess { base: inner, .. }
            | TypedExprKind::Unary { expr: inner, .. }
            | TypedExprKind::Cast { expr: inner, .. } => self.expr_may_mutate_place(inner, place),
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_may_mutate_place(e, place)),
            TypedExprKind::EnumConstruct { args, .. } => args
                .iter()
                .any(|(_, e)| self.expr_may_mutate_place(e, place)),
            TypedExprKind::Cmp3 { lhs, rhs } | TypedExprKind::Binary { lhs, rhs, .. } => {
                self.expr_may_mutate_place(lhs, place) || self.expr_may_mutate_place(rhs, place)
            }
            TypedExprKind::Call { func, args } => {
                if matches!(
                    place.root,
                    PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
                ) {
                    return true;
                }
                let callee_params = &self.func_ios[func.0].params;
                for (arg, (_, is_var)) in args.iter().zip(callee_params) {
                    if *is_var {
                        if let Some(ap) = self.try_expr_place(arg) {
                            if self.places_may_alias(ap, place) {
                                return true;
                            }
                        } else {
                            return true;
                        }
                    }
                    if self.expr_may_mutate_place(arg, place) {
                        return true;
                    }
                }
                false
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
                        self.pattern_may_mutate_place(&a.pattern, place)
                            || block_may_mutate_place(self, &a.body, place)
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
            TypedExprKind::FieldAccess { base, .. } => self.expr_has_control_or_side_effects(base),
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::EnumConstruct { args, .. } => args
                .iter()
                .any(|(_, e)| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::Unary { expr: inner, .. } | TypedExprKind::Cast { expr: inner, .. } => {
                self.expr_has_control_or_side_effects(inner)
            }
            TypedExprKind::Cmp3 { lhs, rhs } | TypedExprKind::Binary { lhs, rhs, .. } => {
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
                        Self::pattern_has_side_effects(&a.pattern)
                            || block_has_control_or_side_effects(self, &a.body)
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
            TypedExprKind::FieldAccess { base, offset_trits } => {
                let base_place = if let Some(bp) = self.try_expr_place(base) {
                    bp
                } else {
                    self.lower_expr(base, None)
                };
                let src = base_place.project(i64::from(*offset_trits), expr.ty);
                if let Some(d) = dst {
                    if d != src {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
            TypedExprKind::StructLit {
                struct_id: _,
                fields,
            } => {
                let d = match dst {
                    Some(cand)
                        if self.is_temp_place(cand)
                            || !fields.iter().any(|(_, e)| {
                                self.expr_may_read_place(e, cand)
                                    || self.expr_may_mutate_place(e, cand)
                                    || self.expr_has_control_or_side_effects(e)
                            }) =>
                    {
                        cand
                    }
                    Some(_) | None => self.new_temp(expr.ty),
                };
                for (off, fexpr) in fields {
                    let fdst = d.project(i64::from(*off), fexpr.ty);
                    let res = self.lower_expr(fexpr, Some(fdst));
                    if res != fdst {
                        self.emit(MirStmt::Copy {
                            dst: fdst,
                            src: res,
                        });
                    }
                }
                d
            }
            TypedExprKind::EnumConstruct {
                enum_id,
                variant_idx,
                args,
            } => {
                let d = match dst {
                    Some(cand)
                        if self.is_temp_place(cand)
                            || !args.iter().any(|(_, e)| {
                                self.expr_may_read_place(e, cand)
                                    || self.expr_may_mutate_place(e, cand)
                                    || self.expr_has_control_or_side_effects(e)
                            }) =>
                    {
                        cand
                    }
                    Some(_) | None => self.new_temp(expr.ty),
                };
                let edef = &self.types.enums[enum_id.0];
                let tag_ty = edef.tag_ty;
                let tag_dst = d.project(0, tag_ty);
                let vdef = &edef.variants[*variant_idx];
                if tag_ty == Type::Trit {
                    self.emit(MirStmt::ConstTrit {
                        dst: tag_dst,
                        value: vdef.tag_value as i8,
                    });
                } else {
                    self.emit(MirStmt::ConstInt {
                        dst: tag_dst,
                        value: vdef.tag_value,
                    });
                }
                for (off, aexpr) in args {
                    let adst = d.project(i64::from(*off), aexpr.ty);
                    let res = self.lower_expr(aexpr, Some(adst));
                    if res != adst {
                        self.emit(MirStmt::Copy {
                            dst: adst,
                            src: res,
                        });
                    }
                }
                let tail_len = edef.max_payload_width_trits - vdef.payload_width_trits;
                if tail_len > 0 {
                    let tail_off = i64::from(edef.payload_offset_trits + vdef.payload_width_trits);
                    self.emit(MirStmt::ZeroRange {
                        dst: d,
                        offset_trits: tail_off,
                        len_trits: tail_len,
                    });
                }
                d
            }
            TypedExprKind::Cmp3 { lhs, rhs } => {
                let d = self.alloc_dst(dst, expr.ty);
                let mut l = self.lower_expr(lhs, None);
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r = self.lower_expr(rhs, None);
                self.emit(MirStmt::Cmp3 {
                    dst: d,
                    lhs: l,
                    rhs: r,
                });
                d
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

                // Unit-only enum == / != compares tag slots directly.
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                    if let Type::Enum(eid) = lhs.ty {
                        let tag_ty = self.types.enums[eid.0].tag_ty;
                        let d = self.alloc_dst(dst, expr.ty);
                        let mut l_enum = self.lower_expr(lhs, None);
                        if self.expr_may_mutate_place(rhs, l_enum) {
                            let pinned = self.new_temp(l_enum.ty);
                            self.emit(MirStmt::Copy {
                                dst: pinned,
                                src: l_enum,
                            });
                            l_enum = pinned;
                        }
                        let r_enum = self.lower_expr(rhs, None);
                        self.emit(MirStmt::Binary {
                            dst: d,
                            op: *op,
                            lhs: l_enum.project(0, tag_ty),
                            rhs: r_enum.project(0, tag_ty),
                        });
                        return d;
                    }
                }

                let d = self.alloc_dst(dst, expr.ty);
                let rhs_has_effects = self.expr_has_control_or_side_effects(rhs);
                let safe_d_target = self.is_temp_place(d) || !rhs_has_effects;
                let l_dst = if safe_d_target
                    && !self.expr_may_read_place(rhs, d)
                    && lhs.ty == d.ty
                    && !matches!(
                        lhs.kind,
                        TypedExprKind::Var { .. } | TypedExprKind::FieldAccess { .. }
                    ) {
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
                    && !self.places_may_alias(l, d)
                    && !matches!(
                        rhs.kind,
                        TypedExprKind::Var { .. } | TypedExprKind::FieldAccess { .. }
                    ) {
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
                    if self.types.width_trits(to_ty) > self.types.width_trits(*from_ty) {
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
                let callee_info = &self.func_ios[func.0];
                let ret_ty = callee_info.return_type;
                let callee_params = &callee_info.params;

                let mut arg_entries: Vec<(Place, bool)> = Vec::with_capacity(args.len());
                for (i, (arg, (pty, is_var))) in args.iter().zip(callee_params).enumerate() {
                    let is_indirect = *is_var || pty.is_composite();
                    let mut p = if *is_var {
                        self.try_expr_place(arg)
                            .expect("checked var argument has addressable place")
                    } else {
                        self.lower_expr(arg, None)
                    };
                    if !*is_var
                        && args[i + 1..]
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
                    arg_entries.push((p, is_indirect));
                }

                let call_args: Vec<CallArg> = arg_entries
                    .iter()
                    .map(|&(p, is_ind)| {
                        if is_ind {
                            CallArg::ByAddr(p)
                        } else {
                            CallArg::ByValue(p)
                        }
                    })
                    .collect();

                if callee_info.has_sret {
                    // §6.1 Anti-alias sret rule: if caller destination may overlap any input or global,
                    // allocate a fresh temporary sret slot!
                    let safe_dst = dst.filter(|&cand| {
                        self.is_temp_place(cand)
                            || (!matches!(
                                cand.root,
                                PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_)
                            ) && !args.iter().any(|a| {
                                self.expr_may_read_place(a, cand)
                                    || self.expr_may_mutate_place(a, cand)
                            }) && !arg_entries
                                .iter()
                                .any(|&(ap, _)| self.places_may_alias(ap, cand)))
                    });
                    let sret_dst = match safe_dst {
                        Some(d) => d,
                        None => self.new_temp(ret_ty),
                    };
                    self.emit(MirStmt::Call {
                        dst: Some(sret_dst),
                        func: *func,
                        args: call_args,
                    });
                    sret_dst
                } else {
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
                        args: call_args,
                    });
                    call_dst.unwrap_or(Place::return_slot(Type::Unit))
                }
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
                    || arms.iter().any(|a| {
                        ctx.pattern_may_read_place(&a.pattern, place)
                            || block_may_read_place(ctx, &a.body, place)
                    })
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
            TypedStmt::Assign { target, value } => {
                if ctx.places_may_alias(ctx.lower_typed_place(target), place)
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
                    || arms.iter().any(|a| {
                        ctx.pattern_may_mutate_place(&a.pattern, place)
                            || block_may_mutate_place(ctx, &a.body, place)
                    })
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
                    || arms.iter().any(|a| {
                        LowerCtx::pattern_has_side_effects(&a.pattern)
                            || block_has_control_or_side_effects(ctx, &a.body)
                    })
                {
                    return true;
                }
            }
        }
    }
    false
}
