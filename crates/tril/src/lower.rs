//! Lowers Typed HIR into Place-based TCIM-MIR (§5.1, §6.1, §6.4, §7, P3-A4a).

use std::collections::{HashMap, HashSet};

use crate::ast::BinaryOp;
use crate::hir::*;
use crate::mir::*;
use crate::types::{ListId, Type, TypeRegistry};

mod alias;
mod cleanup;
mod expr;
mod lists;
mod stmt;
mod strings;
use alias::pack_temp_slots;
use cleanup::{lower_list_drop_glue, CleanupFrame};

struct FuncIoInfo {
    return_type: Type,
    has_sret: bool,
    has_self: bool,
    params: Vec<(Type, bool, bool)>, // (type, is_var, is_move_param)
}

fn list_elem_reaches_list(types: &TypeRegistry, target: ListId) -> bool {
    let mut visited: HashSet<Type> = HashSet::new();
    let mut stack = vec![types.lists[target.0].elem];
    while let Some(ty) = stack.pop() {
        if let Type::List(lid) = ty {
            if lid == target {
                return true;
            }
        }
        if !visited.insert(ty) {
            continue;
        }
        match ty {
            Type::List(lid) => stack.push(types.lists[lid.0].elem),
            Type::Struct(sid) => {
                for f in &types.structs[sid.0].fields {
                    stack.push(f.ty);
                }
            }
            Type::Enum(eid) => {
                for v in &types.enums[eid.0].variants {
                    for f in &v.fields {
                        stack.push(f.ty);
                    }
                }
            }
            Type::Vec(vid) => {
                let v = &types.vecs[vid.0];
                if v.len > 0 {
                    stack.push(v.elem);
                }
            }
            _ => {}
        }
    }
    false
}

pub fn lower_program(prog: &TypedProgram) -> MirProgram {
    let mut types = prog.types.clone();
    types
        .intern_vec_checked(Type::I27, 5)
        .expect("five-word syscall buffer");
    let mut globals = Vec::with_capacity(prog.globals.len());
    for g in &prog.globals {
        globals.push(MirGlobal {
            name: g.name.clone(),
            ty: g.ty,
        });
    }
    let global_is_var: Vec<bool> = prog.globals.iter().map(|g| g.is_var).collect();

    let mut func_ios: Vec<FuncIoInfo> = prog
        .funcs
        .iter()
        .map(|f| FuncIoInfo {
            return_type: f.return_type,
            has_sret: f.return_type.is_composite(),
            has_self: f
                .params
                .first()
                .is_some_and(|id| f.locals[id.0].name == "self"),
            params: f
                .params
                .iter()
                .map(|pid| {
                    let v = &f.locals[pid.0];
                    (v.ty, v.is_var, v.is_move_param)
                })
                .collect(),
        })
        .collect();

    if !prog.globals.is_empty() {
        func_ios.push(FuncIoInfo {
            return_type: Type::Unit,
            has_sret: false,
            has_self: false,
            params: Vec::new(),
        });
    }

    let mut list_drop_glue: HashMap<ListId, FuncId> = HashMap::new();
    let mut list_drop_order: Vec<(ListId, FuncId)> = Vec::new();
    for idx in 0..types.lists.len() {
        let lid = ListId(idx);
        if list_elem_reaches_list(&types, lid) {
            let glue_id = FuncId(func_ios.len());
            func_ios.push(FuncIoInfo {
                return_type: Type::Unit,
                has_sret: false,
                has_self: false,
                params: vec![(Type::List(lid), true, false)],
            });
            list_drop_glue.insert(lid, glue_id);
            list_drop_order.push((lid, glue_id));
        }
    }

    let mut extra_thunks: Vec<MirFunc> = Vec::new();
    let mut mir_vtables: Vec<MirVtable> = Vec::with_capacity(types.vtables.len());
    let mut vt_thunk_cache: HashMap<(Type, FuncId), FuncId> = HashMap::new();
    for vt in &types.vtables {
        let mut method_ids = Vec::with_capacity(vt.methods.len());
        for &raw_fid in &vt.methods {
            let fid = FuncId(raw_fid);
            if func_ios[fid.0].params[0].1 || vt.concrete_ty.is_composite() {
                method_ids.push(fid);
            } else if let Some(&cached) = vt_thunk_cache.get(&(vt.concrete_ty, fid)) {
                method_ids.push(cached);
            } else {
                let thunk_id = FuncId(func_ios.len());
                let callee_io = &func_ios[fid.0];
                let return_type = callee_io.return_type;
                let mut thunk_param_specs = Vec::with_capacity(callee_io.params.len());
                thunk_param_specs.push((vt.concrete_ty, true, false));
                thunk_param_specs.extend(callee_io.params[1..].iter().copied());
                let (has_sret, params, io_size) =
                    compute_io_layout(&types, callee_io.return_type, &thunk_param_specs);
                let mut call_args = Vec::with_capacity(callee_io.params.len());
                call_args.push(CallArg::ByValue(Place::indirect_param(0, vt.concrete_ty)));
                for (i, param) in params[1..].iter().enumerate() {
                    let pty = param.ty;
                    let is_ind = param.is_indirect;
                    let arg_p = if is_ind {
                        Place::indirect_param(i + 1, pty)
                    } else {
                        Place::param(i + 1, pty)
                    };
                    call_args.push(if is_ind {
                        CallArg::ByAddr(arg_p)
                    } else {
                        CallArg::ByValue(arg_p)
                    });
                }
                let call_dst = if has_sret {
                    Some(Place::sret_ptr(callee_io.return_type))
                } else if callee_io.return_type != Type::Unit {
                    Some(Place::return_slot(callee_io.return_type))
                } else {
                    None
                };
                func_ios.push(FuncIoInfo {
                    return_type,
                    has_sret,
                    has_self: false,
                    params: thunk_param_specs,
                });
                extra_thunks.push(MirFunc {
                    id: thunk_id,
                    symbol: format!("__vthunk_{}_{}", vt.id.0, fid.0),
                    has_sret,
                    params,
                    return_type,
                    io_size,
                    locals: Vec::new(),
                    locals_trits: 0,
                    blocks: vec![BasicBlock {
                        id: BlockId(0),
                        stmts: vec![MirStmt::Call {
                            dst: call_dst,
                            func: fid,
                            args: call_args,
                        }],
                        term: MirTerm::Return,
                    }],
                    source_file: None,
                    source_line: 0,
                });
                vt_thunk_cache.insert((vt.concrete_ty, fid), thunk_id);
                method_ids.push(thunk_id);
            }
        }
        mir_vtables.push(MirVtable {
            id: vt.id,
            label: format!("__vt_{}", vt.id.0),
            methods: method_ids,
        });
    }

    let mut mir_funcs = Vec::with_capacity(func_ios.len());
    for f in &prog.funcs {
        mir_funcs.push(lower_func(
            &types,
            f,
            &func_ios,
            &global_is_var,
            &list_drop_glue,
        ));
    }

    if !prog.globals.is_empty() {
        let init_id = FuncId(mir_funcs.len());
        mir_funcs.push(lower_global_init(
            &types,
            init_id,
            prog,
            &func_ios,
            &global_is_var,
            &list_drop_glue,
        ));
    }

    for (lid, glue_id) in list_drop_order {
        mir_funcs.push(lower_list_drop_glue(
            &types,
            glue_id,
            lid,
            &func_ios,
            &global_is_var,
            &list_drop_glue,
        ));
    }

    mir_funcs.extend(extra_thunks);

    MirProgram {
        types,
        globals,
        vtables: mir_vtables,
        funcs: mir_funcs,
        main_id: prog.main_id,
    }
}

fn expr_has_addr_place(expr: &TypedExpr) -> bool {
    match &expr.kind {
        TypedExprKind::Var { .. }
        | TypedExprKind::Deref { .. }
        | TypedExprKind::SliceIndex { .. } => true,
        TypedExprKind::FieldAccess { base, .. }
        | TypedExprKind::Index { target: base, .. }
        | TypedExprKind::ListIndex { target: base, .. } => expr_has_addr_place(base),
        _ => false,
    }
}

fn compute_io_layout(
    types: &TypeRegistry,
    ret_ty: Type,
    param_specs: &[(Type, bool, bool)],
) -> (bool, Vec<MirParam>, i64) {
    let has_sret = ret_ty.is_composite();
    let mut off = if has_sret {
        81
    } else {
        54 + i64::from(types.width_trits(ret_ty))
    };
    let mut params = Vec::with_capacity(param_specs.len());
    for &(pty, is_var, _is_move) in param_specs {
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
    list_drop_glue: &HashMap<ListId, FuncId>,
) -> MirFunc {
    let mut ctx = LowerCtx {
        types,
        func_ios,
        global_is_var,
        list_drop_glue,
        param_is_var: Vec::new(),
        func_ret_ty: Type::Unit,
        param_info: HashMap::new(),
        local_places: HashMap::new(),
        local_tys: HashMap::new(),
        local_is_var: HashMap::new(),
        borrowed_ptr_locals: HashMap::new(),
        drop_flags: HashMap::new(),
        cleanup_stack: Vec::new(),
        entry_flag_inits: Vec::new(),
        partial_group_counter: 0,
        temp_locals: HashSet::new(),
        addr_taken_temps: HashSet::new(),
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
        last_source_line: 0,
    };

    for (idx, g) in prog.globals.iter().enumerate() {
        if let Some(init) = &g.init {
            ctx.push_temp_scope();
            let dst = Place::global(idx, g.ty);
            let res = ctx.lower_expr(init, Some(dst));
            if !ctx.terminated && res != dst && types.width_trits(g.ty) > 0 {
                ctx.emit(MirStmt::Copy { dst, src: res });
            }
            ctx.pop_and_drop_cleanup_frame();
            if ctx.terminated {
                break;
            }
        }
    }
    ctx.set_term(MirTerm::Return);

    ctx.prepend_entry_flag_inits();
    let mut mir_fn = MirFunc {
        id,
        symbol: "__init_globals".to_string(),
        has_sret: false,
        params: Vec::new(),
        return_type: Type::Unit,
        io_size: 54,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
        source_file: None,
        source_line: 0,
    };
    pack_temp_slots(&mut mir_fn, types, &ctx.temp_locals, &ctx.addr_taken_temps);
    mir_fn
}

fn lower_func(
    types: &TypeRegistry,
    f: &TypedFunc,
    func_ios: &[FuncIoInfo],
    global_is_var: &[bool],
    list_drop_glue: &HashMap<ListId, FuncId>,
) -> MirFunc {
    let param_specs: Vec<(Type, bool, bool)> = f
        .params
        .iter()
        .map(|pid| {
            let v = &f.locals[pid.0];
            (v.ty, v.is_var, v.is_move_param)
        })
        .collect();
    let param_is_var: Vec<bool> = param_specs.iter().map(|&(_, iv, _)| iv).collect();
    let (has_sret, params, io_size) = compute_io_layout(types, f.return_type, &param_specs);

    let mut ctx = LowerCtx {
        types,
        func_ios,
        global_is_var,
        list_drop_glue,
        param_is_var,
        func_ret_ty: f.return_type,
        param_info: HashMap::new(),
        local_places: HashMap::new(),
        local_tys: HashMap::new(),
        local_is_var: HashMap::new(),
        borrowed_ptr_locals: HashMap::new(),
        drop_flags: HashMap::new(),
        cleanup_stack: Vec::new(),
        entry_flag_inits: Vec::new(),
        partial_group_counter: 0,
        temp_locals: HashSet::new(),
        addr_taken_temps: HashSet::new(),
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
        last_source_line: 0,
    };

    let mut entry_owned_params = Vec::new();
    for (i, (pid, mp)) in f.params.iter().zip(&params).enumerate() {
        ctx.param_info.insert(*pid, (i, mp.is_indirect));
        let v = &f.locals[pid.0];
        ctx.local_tys.insert(*pid, v.ty);
        if v.is_move_param && types.needs_drop(v.ty) {
            let flag = ctx.alloc_local(format!("__drop_{}", v.name), Type::Bool);
            ctx.emit(MirStmt::ConstBool {
                dst: flag,
                value: true,
            });
            ctx.drop_flags.insert(*pid, flag);
            entry_owned_params.push(*pid);
        }
    }
    for v in &f.locals {
        if v.is_borrowed_ptr {
            let ptr_p = ctx.alloc_local(format!("__for_ptr_{}", v.name), Type::I27);
            if let PlaceRoot::Local(ptr_lid) = ptr_p.root {
                ctx.borrowed_ptr_locals.insert(v.id, ptr_lid);
            }
            ctx.local_tys.insert(v.id, v.ty);
        } else if !v.is_param {
            let p = ctx.alloc_local(v.name.clone(), v.ty);
            if let PlaceRoot::Local(lid) = p.root {
                ctx.local_is_var.insert(lid, v.is_var);
            }
            ctx.local_places.insert(v.id, p);
            ctx.local_tys.insert(v.id, v.ty);
            if types.needs_drop(v.ty) {
                let flag = ctx.alloc_local(format!("__drop_{}", v.name), Type::Bool);
                ctx.emit(MirStmt::ConstBool {
                    dst: flag,
                    value: false,
                });
                ctx.drop_flags.insert(v.id, flag);
            }
        }
    }

    ctx.push_lexical_scope(&entry_owned_params);
    ctx.lower_block(&f.body);
    ctx.pop_and_drop_cleanup_frame();
    if !ctx.terminated {
        ctx.set_term(MirTerm::Return);
    }

    ctx.prepend_entry_flag_inits();
    let mut mir_fn = MirFunc {
        id: f.id,
        symbol: f.symbol.clone(),
        has_sret,
        params,
        return_type: f.return_type,
        io_size,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
        source_file: f.source_file.clone(),
        source_line: u32::try_from(f.span.line).unwrap_or(0),
    };
    pack_temp_slots(&mut mir_fn, types, &ctx.temp_locals, &ctx.addr_taken_temps);
    mir_fn
}

struct LowerCtx<'a> {
    types: &'a TypeRegistry,
    func_ios: &'a [FuncIoInfo],
    global_is_var: &'a [bool],
    list_drop_glue: &'a HashMap<ListId, FuncId>,
    param_is_var: Vec<bool>,
    func_ret_ty: Type,
    param_info: HashMap<VarId, (usize, bool)>,
    local_places: HashMap<VarId, Place>,
    local_tys: HashMap<VarId, Type>,
    local_is_var: HashMap<LocalId, bool>,
    borrowed_ptr_locals: HashMap<VarId, LocalId>,
    drop_flags: HashMap<VarId, Place>,
    cleanup_stack: Vec<CleanupFrame>,
    entry_flag_inits: Vec<MirStmt>,
    partial_group_counter: usize,
    temp_locals: HashSet<LocalId>,
    addr_taken_temps: HashSet<LocalId>,
    locals: Vec<MirLocal>,
    locals_trits: i64,
    blocks: Vec<BasicBlock>,
    cur_bb: BlockId,
    terminated: bool,
    loop_stack: Vec<(BlockId, BlockId, usize)>,
    temp_counter: usize,
    last_source_line: u32,
}

impl<'a> LowerCtx<'a> {
    fn alloc_local(&mut self, name: String, ty: Type) -> Place {
        let w = i64::from(self.types.width_trits(ty));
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
            self.emit(MirStmt::LifetimeStart(lid));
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
        } else if let Some(&ptr_lid) = self.borrowed_ptr_locals.get(&id) {
            Place::indirect_local(ptr_lid, ty)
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

    fn lower_typed_place(&mut self, p: &TypedPlace) -> Place {
        let mut cur = match &p.root {
            TypedPlaceRoot::Var { id, is_global } => self.var_place(*id, *is_global, p.ty),
            TypedPlaceRoot::Deref(ptr_expr) => {
                let raw_ptr = self.lower_expr(ptr_expr, None);
                if self.terminated {
                    return raw_ptr;
                }
                let ptr_tmp = self.new_temp(ptr_expr.ty);
                self.emit(MirStmt::Copy {
                    dst: ptr_tmp,
                    src: raw_ptr,
                });
                let PlaceRoot::Local(ptr_lid) = ptr_tmp.root else {
                    unreachable!();
                };
                self.addr_taken_temps.insert(ptr_lid);
                Place::indirect_local(ptr_lid, p.ty)
            }
        };
        for step in &p.steps {
            match step {
                TypedPlaceStep::StaticOffset(off) => {
                    cur = cur.project(i64::from(*off), p.ty);
                }
                TypedPlaceStep::DynamicIndex {
                    index,
                    len,
                    elem_width_trits,
                } => {
                    let idx_p = self.lower_expr(index, None);
                    if self.terminated {
                        return idx_p;
                    }
                    self.emit(MirStmt::BoundsCheck {
                        index: idx_p,
                        len: *len,
                    });
                    let ptr_p = self.new_temp(Type::I27);
                    let PlaceRoot::Local(ptr_lid) = ptr_p.root else {
                        unreachable!();
                    };
                    if let PlaceRoot::Local(base_lid) = cur.root {
                        if self.temp_locals.contains(&base_lid) {
                            self.addr_taken_temps.insert(base_lid);
                        }
                    }
                    self.emit(MirStmt::IndexAddr {
                        dst_ptr: ptr_p,
                        base: cur,
                        index: idx_p,
                        stride_trits: *elem_width_trits,
                    });
                    cur = Place::indirect_local(ptr_lid, p.ty);
                }
                TypedPlaceStep::ListDynamicIndex {
                    index,
                    elem_width_trits,
                } => {
                    let idx_p = self.lower_expr(index, None);
                    if self.terminated {
                        return idx_p;
                    }
                    self.emit(MirStmt::DynamicBoundsCheck {
                        index: idx_p,
                        len: cur.project(27, Type::I27),
                    });
                    let ptr_p = self.new_temp(Type::I27);
                    let PlaceRoot::Local(ptr_lid) = ptr_p.root else {
                        unreachable!();
                    };
                    self.emit(MirStmt::DynamicIndexAddr {
                        dst_ptr: ptr_p,
                        data_addr: cur.project(0, Type::I27),
                        index: idx_p,
                        stride_trits: *elem_width_trits,
                    });
                    cur = Place::indirect_local(ptr_lid, p.ty);
                }
            }
        }
        cur
    }

    fn lower_expr_addr_place(&mut self, expr: &TypedExpr) -> Place {
        match &expr.kind {
            TypedExprKind::Var { id, is_global } => self.var_place(*id, *is_global, expr.ty),
            TypedExprKind::Deref { ptr } => {
                let raw_ptr = self.lower_expr(ptr, None);
                if self.terminated {
                    return raw_ptr;
                }
                let ptr_tmp = self.new_temp(ptr.ty);
                self.emit(MirStmt::Copy {
                    dst: ptr_tmp,
                    src: raw_ptr,
                });
                let PlaceRoot::Local(ptr_lid) = ptr_tmp.root else {
                    unreachable!();
                };
                self.addr_taken_temps.insert(ptr_lid);
                Place::indirect_local(ptr_lid, expr.ty)
            }
            TypedExprKind::FieldAccess {
                base, offset_trits, ..
            } => {
                let base = self.lower_expr_addr_place(base);
                if self.terminated {
                    return base;
                }
                base.project(i64::from(*offset_trits), expr.ty)
            }
            TypedExprKind::Index {
                target,
                index,
                len,
                elem_width_trits,
                const_index,
            } => {
                let base_p = self.lower_expr_addr_place(target);
                if self.terminated {
                    return base_p;
                }
                if let Some(k) = const_index {
                    base_p.project(i64::from(k * elem_width_trits), expr.ty)
                } else {
                    let idx_p = self.lower_expr(index, None);
                    if self.terminated {
                        return idx_p;
                    }
                    self.emit(MirStmt::BoundsCheck {
                        index: idx_p,
                        len: *len,
                    });
                    let ptr_p = self.new_temp(Type::I27);
                    let PlaceRoot::Local(ptr_lid) = ptr_p.root else {
                        unreachable!();
                    };
                    if let PlaceRoot::Local(base_lid) = base_p.root {
                        if self.temp_locals.contains(&base_lid) {
                            self.addr_taken_temps.insert(base_lid);
                        }
                    }
                    self.emit(MirStmt::IndexAddr {
                        dst_ptr: ptr_p,
                        base: base_p,
                        index: idx_p,
                        stride_trits: *elem_width_trits,
                    });
                    Place::indirect_local(ptr_lid, expr.ty)
                }
            }
            TypedExprKind::ListIndex {
                target,
                index,
                elem_width_trits,
            }
            | TypedExprKind::SliceIndex {
                slice: target,
                index,
                elem_width_trits,
            } => {
                let base_p = if let Some(tp) = self.try_expr_place(target) {
                    tp
                } else {
                    self.lower_expr(target, None)
                };
                if self.terminated {
                    return base_p;
                }
                let idx_p = self.lower_expr(index, None);
                if self.terminated {
                    return idx_p;
                }
                self.emit(MirStmt::DynamicBoundsCheck {
                    index: idx_p,
                    len: base_p.project(27, Type::I27),
                });
                let ptr_p = self.new_temp(Type::I27);
                let PlaceRoot::Local(ptr_lid) = ptr_p.root else {
                    unreachable!();
                };
                self.emit(MirStmt::DynamicIndexAddr {
                    dst_ptr: ptr_p,
                    data_addr: base_p.project(0, Type::I27),
                    index: idx_p,
                    stride_trits: *elem_width_trits,
                });
                Place::indirect_local(ptr_lid, expr.ty)
            }
            _ => unreachable!("checked addressable place expression"),
        }
    }

    fn try_expr_place(&self, expr: &TypedExpr) -> Option<Place> {
        match &expr.kind {
            TypedExprKind::Var { id, is_global } => Some(self.var_place(*id, *is_global, expr.ty)),
            TypedExprKind::FieldAccess {
                base, offset_trits, ..
            } => Some(
                self.try_expr_place(base)?
                    .project(i64::from(*offset_trits), expr.ty),
            ),
            TypedExprKind::Index {
                target,
                elem_width_trits,
                const_index: Some(k),
                ..
            } => Some(
                self.try_expr_place(target)?
                    .project(i64::from(k * elem_width_trits), expr.ty),
            ),
            _ => None,
        }
    }
}
