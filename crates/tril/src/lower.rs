//! Lowers Typed HIR into Place-based TCIM-MIR (§5.1, §6.1, §6.4, §7, P3-A4a).

use std::collections::{HashMap, HashSet};

use crate::ast::BinaryOp;
use crate::hir::*;
use crate::mir::*;
use crate::types::{ListId, Type, TypeRegistry};

mod lists;
mod strings;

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
    };
    pack_temp_slots(&mut mir_fn, types, &ctx.temp_locals, &ctx.addr_taken_temps);
    mir_fn
}

fn lower_list_drop_glue(
    types: &TypeRegistry,
    id: FuncId,
    lid: ListId,
    func_ios: &[FuncIoInfo],
    global_is_var: &[bool],
    list_drop_glue: &HashMap<ListId, FuncId>,
) -> MirFunc {
    let param_specs = [(Type::List(lid), true, false)];
    let (has_sret, params, io_size) = compute_io_layout(types, Type::Unit, &param_specs);
    let mut ctx = LowerCtx {
        types,
        func_ios,
        global_is_var,
        list_drop_glue,
        param_is_var: vec![true],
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
    };

    ctx.drop_list(Place::indirect_param(0, Type::List(lid)), lid);
    if !ctx.terminated {
        ctx.set_term(MirTerm::Return);
    }
    ctx.prepend_entry_flag_inits();
    let mut mir_fn = MirFunc {
        id,
        symbol: format!("__drop_list_{}", lid.0),
        has_sret,
        params,
        return_type: Type::Unit,
        io_size,
        locals: ctx.locals,
        locals_trits: ctx.locals_trits,
        blocks: ctx.blocks,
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
    };
    pack_temp_slots(&mut mir_fn, types, &ctx.temp_locals, &ctx.addr_taken_temps);
    mir_fn
}

#[derive(Clone)]
struct CleanupEntry {
    place: Place,
    ty: Type,
    flag: Place,
    partial_group: Option<usize>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CleanupFrameKind {
    Lexical,
    Temp,
}

struct CleanupFrame {
    kind: CleanupFrameKind,
    entries: Vec<CleanupEntry>,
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

    fn alloc_zeroed_drop_flag(&mut self, prefix: &str) -> Place {
        let flag = self.alloc_local(
            format!("{prefix}_{}", self.entry_flag_inits.len()),
            Type::Bool,
        );
        self.entry_flag_inits.push(MirStmt::ConstBool {
            dst: flag,
            value: false,
        });
        flag
    }

    fn prepend_entry_flag_inits(&mut self) {
        if !self.entry_flag_inits.is_empty() {
            self.entry_flag_inits.append(&mut self.blocks[0].stmts);
            self.blocks[0].stmts = std::mem::take(&mut self.entry_flag_inits);
        }
    }

    fn var_cleanup_entry(&self, vid: VarId) -> Option<CleanupEntry> {
        let flag = *self.drop_flags.get(&vid)?;
        let ty = self.local_tys[&vid];
        Some(CleanupEntry {
            place: self.var_place(vid, false, ty),
            ty,
            flag,
            partial_group: None,
        })
    }

    fn push_lexical_scope(&mut self, vars: &[VarId]) {
        let entries = vars
            .iter()
            .filter_map(|&vid| self.var_cleanup_entry(vid))
            .collect();
        self.cleanup_stack.push(CleanupFrame {
            kind: CleanupFrameKind::Lexical,
            entries,
        });
    }

    fn push_temp_scope(&mut self) {
        self.cleanup_stack.push(CleanupFrame {
            kind: CleanupFrameKind::Temp,
            entries: Vec::new(),
        });
    }

    fn pin_cond_before_temp_drop(&mut self, c: Place) -> Place {
        if !self.terminated
            && self
                .cleanup_stack
                .last()
                .is_some_and(|f| !f.entries.is_empty())
        {
            let pinned = self.new_temp(Type::Bool);
            self.emit(MirStmt::Copy {
                dst: pinned,
                src: c,
            });
            pinned
        } else {
            c
        }
    }

    fn pop_and_drop_cleanup_frame(&mut self) {
        let frame = self.cleanup_stack.pop().expect("active cleanup frame");
        if !self.terminated {
            for entry in frame.entries.into_iter().rev() {
                self.emit_drop_entry_if_live(&entry);
            }
        }
    }

    fn temp_entries(&mut self) -> &mut Vec<CleanupEntry> {
        &mut self
            .cleanup_stack
            .iter_mut()
            .rev()
            .find(|frame| frame.kind == CleanupFrameKind::Temp)
            .expect("active full expression")
            .entries
    }

    fn arm_temp_entry(&mut self, place: Place, ty: Type, partial_group: Option<usize>) {
        if self.terminated || !self.types.needs_drop(ty) {
            return;
        }
        let flag = self.alloc_zeroed_drop_flag(if partial_group.is_some() {
            "__pdrop"
        } else {
            "__tdrop"
        });
        self.emit(MirStmt::ConstBool {
            dst: flag,
            value: true,
        });
        self.temp_entries().push(CleanupEntry {
            place,
            ty,
            flag,
            partial_group,
        });
    }

    fn register_temp_drop(&mut self, place: Place, ty: Type) {
        self.arm_temp_entry(place, ty, None);
    }

    fn begin_partial_group(&mut self) -> usize {
        self.partial_group_counter += 1;
        self.partial_group_counter
    }

    fn arm_partial_drop(&mut self, group_id: usize, place: Place, ty: Type) {
        self.arm_temp_entry(place, ty, Some(group_id));
    }

    fn disarm_partial_group(&mut self, group_id: usize, emit_clear: bool) {
        let mut flags = Vec::new();
        self.temp_entries().retain(|entry| {
            if entry.partial_group == Some(group_id) {
                flags.push(entry.flag);
                false
            } else {
                true
            }
        });
        if emit_clear && !self.terminated {
            for dst in flags {
                self.emit(MirStmt::ConstBool { dst, value: false });
            }
        }
    }

    fn emit_drop_entry_if_live(&mut self, entry: &CleanupEntry) {
        if self.terminated || !self.types.needs_drop(entry.ty) {
            return;
        }
        let drop_bb = self.new_block();
        let skip_bb = self.new_block();
        self.set_term(MirTerm::BranchBool {
            cond: entry.flag,
            true_bb: drop_bb,
            false_bb: skip_bb,
        });
        self.switch_to(drop_bb);
        self.emit(MirStmt::ConstBool {
            dst: entry.flag,
            value: false,
        });
        self.emit_drop_place(entry.place, entry.ty);
        self.set_term(MirTerm::Goto(skip_bb));
        self.switch_to(skip_bb);
    }

    fn emit_drop_var_if_live(&mut self, vid: VarId) {
        if let Some(entry) = self.var_cleanup_entry(vid) {
            self.emit_drop_entry_if_live(&entry);
        }
    }

    fn unwind_cleanups_from(&mut self, from_depth: usize) {
        let entries: Vec<_> = self.cleanup_stack[from_depth..]
            .iter()
            .rev()
            .flat_map(|frame| frame.entries.iter().rev().cloned())
            .collect();
        for entry in entries {
            self.emit_drop_entry_if_live(&entry);
        }
    }

    fn emit_drop_place(&mut self, place: Place, ty: Type) {
        if !self.types.needs_drop(ty) {
            return;
        }
        match ty {
            Type::String => self.drop_string(place),
            Type::List(lid) => {
                if let Some(&glue_id) = self.list_drop_glue.get(&lid) {
                    if let PlaceRoot::Local(loc) = place.root {
                        if self.temp_locals.contains(&loc) {
                            self.addr_taken_temps.insert(loc);
                        }
                    }
                    self.emit(MirStmt::Call {
                        dst: None,
                        func: glue_id,
                        args: vec![CallArg::ByAddr(place)],
                    });
                } else {
                    self.drop_list(place, lid);
                }
            }
            Type::Struct(sid) => {
                let st = self.types.structs[sid.0].clone();
                if let Some(df) = st.drop_fn {
                    self.emit(MirStmt::Call {
                        dst: None,
                        func: FuncId(df),
                        args: vec![CallArg::ByAddr(place)],
                    });
                }
                for f in st.fields.iter().rev() {
                    if self.types.needs_drop(f.ty) {
                        self.emit_drop_place(place.project(i64::from(f.offset_trits), f.ty), f.ty);
                    }
                }
            }
            Type::Enum(eid) => {
                let edef = self.types.enums[eid.0].clone();
                let tag_ty = edef.tag_ty;
                let tag_p = place.project(0, tag_ty);
                let join_bb = self.new_block();
                let mut drop_arms: Vec<(BlockId, usize)> = Vec::new();
                for (vidx, vdef) in edef.variants.iter().enumerate() {
                    if vdef.fields.iter().any(|f| self.types.needs_drop(f.ty)) {
                        let vbb = self.new_block();
                        drop_arms.push((vbb, vidx));
                    }
                }
                for (vbb, vidx) in &drop_arms {
                    let lit = self.new_temp(tag_ty);
                    let tv = edef.variants[*vidx].tag_value;
                    if tag_ty == Type::Trit {
                        self.emit(MirStmt::ConstTrit {
                            dst: lit,
                            value: tv as i8,
                        });
                    } else {
                        self.emit(MirStmt::ConstInt {
                            dst: lit,
                            value: tv,
                        });
                    }
                    let cmp = self.new_temp(Type::Bool);
                    self.emit(MirStmt::Binary {
                        dst: cmp,
                        op: BinaryOp::Eq,
                        lhs: tag_p,
                        rhs: lit,
                    });
                    let next_bb = self.new_block();
                    self.set_term(MirTerm::BranchBool {
                        cond: cmp,
                        true_bb: *vbb,
                        false_bb: next_bb,
                    });
                    self.switch_to(next_bb);
                }
                self.set_term(MirTerm::Goto(join_bb));
                for (vbb, vidx) in drop_arms {
                    self.switch_to(vbb);
                    for f in edef.variants[vidx].fields.iter().rev() {
                        if self.types.needs_drop(f.ty) {
                            self.emit_drop_place(
                                place.project(i64::from(f.offset_trits), f.ty),
                                f.ty,
                            );
                        }
                    }
                    self.set_term(MirTerm::Goto(join_bb));
                }
                self.switch_to(join_bb);
            }
            Type::Vec(vid) => {
                let vdef = self.types.vec_def(vid).clone();
                if vdef.len == 0 || !self.types.needs_drop(vdef.elem) {
                    return;
                }
                if let PlaceRoot::Local(lid) = place.root {
                    if self.temp_locals.contains(&lid) {
                        self.addr_taken_temps.insert(lid);
                    }
                }
                let idx_p = self.new_temp(Type::I27);
                self.emit(MirStmt::ConstInt {
                    dst: idx_p,
                    value: i64::from(vdef.len - 1),
                });
                let zero_p = self.new_temp(Type::I27);
                self.emit(MirStmt::ConstInt {
                    dst: zero_p,
                    value: 0,
                });
                let one_p = self.new_temp(Type::I27);
                self.emit(MirStmt::ConstInt {
                    dst: one_p,
                    value: 1,
                });
                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let done_bb = self.new_block();
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                let cond_p = self.new_temp(Type::Bool);
                self.emit(MirStmt::Binary {
                    dst: cond_p,
                    op: BinaryOp::Ge,
                    lhs: idx_p,
                    rhs: zero_p,
                });
                self.set_term(MirTerm::BranchBool {
                    cond: cond_p,
                    true_bb: body_bb,
                    false_bb: done_bb,
                });

                self.switch_to(body_bb);
                let ptr_p = self.new_temp(Type::I27);
                let PlaceRoot::Local(ptr_lid) = ptr_p.root else {
                    unreachable!();
                };
                self.emit(MirStmt::IndexAddr {
                    dst_ptr: ptr_p,
                    base: place,
                    index: idx_p,
                    stride_trits: vdef.elem_width_trits,
                });
                self.emit_drop_place(Place::indirect_local(ptr_lid, vdef.elem), vdef.elem);
                self.emit(MirStmt::Binary {
                    dst: idx_p,
                    op: BinaryOp::Sub,
                    lhs: idx_p,
                    rhs: one_p,
                });
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(done_bb);
            }
            _ => {}
        }
    }

    fn places_may_alias(&self, a: Place, b: Place) -> bool {
        let wa = i64::from(self.types.width_trits(a.ty));
        let wb = i64::from(self.types.width_trits(b.ty));
        if wa == 0 || wb == 0 {
            return false;
        }
        match (a.root, b.root) {
            (r1, r2) if r1 == r2 => {
                if matches!(r1, PlaceRoot::IndirectLocal(_)) {
                    return true;
                }
                let a_end = a.offset_trits + wa;
                let b_end = b.offset_trits + wb;
                a.offset_trits < b_end && b.offset_trits < a_end
            }
            (PlaceRoot::IndirectLocal(_), other) | (other, PlaceRoot::IndirectLocal(_)) => {
                !matches!(
                    other,
                    PlaceRoot::Local(lid)
                        if self.temp_locals.contains(&lid) && !self.addr_taken_temps.contains(&lid)
                )
            }
            (PlaceRoot::SretPtr, PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_))
            | (PlaceRoot::Global(_) | PlaceRoot::IndirectParam(_), PlaceRoot::SretPtr) => false,
            (PlaceRoot::IndirectParam(i), PlaceRoot::IndirectParam(j)) => {
                !(self.param_is_var[i] || self.param_is_var[j])
            }
            (PlaceRoot::Global(_), PlaceRoot::IndirectParam(i))
            | (PlaceRoot::IndirectParam(i), PlaceRoot::Global(_)) => !self.param_is_var[i],
            (PlaceRoot::Global(_), PlaceRoot::Global(_)) => false,
            _ => false,
        }
    }

    fn can_write_vec_op_directly(&self, dst: Place, inputs: &[Place]) -> bool {
        inputs
            .iter()
            .all(|&inp| inp == dst || !self.places_may_alias(dst, inp))
    }

    fn lower_block(&mut self, block: &TypedBlock) {
        self.push_lexical_scope(&block.owned_locals);
        for stmt in &block.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
        self.pop_and_drop_cleanup_frame();
    }

    fn lower_stmt(&mut self, stmt: &TypedStmt) {
        match stmt {
            TypedStmt::Unsafe(block) => {
                self.lower_block(block);
            }
            TypedStmt::Asm { parts } => {
                let mut mir_parts = Vec::with_capacity(parts.len());
                let mut touched_places = Vec::new();
                for part in parts {
                    match part {
                        TypedAsmPart::Raw(s) => mir_parts.push(MirAsmPart::Raw(s.clone())),
                        TypedAsmPart::Slot {
                            root,
                            is_global,
                            field_offset,
                            double_deref,
                            extra_trit_offset,
                        } => {
                            let base_p = self.var_place(*root, *is_global, Type::I27);
                            touched_places.push(base_p);
                            if let PlaceRoot::Local(lid) = base_p.root {
                                if self.temp_locals.contains(&lid) {
                                    self.addr_taken_temps.insert(lid);
                                }
                            }
                            let total_off = *field_offset + *extra_trit_offset;
                            if let PlaceRoot::IndirectParam(_) = base_p.root {
                                if total_off == 0 {
                                    mir_parts.push(MirAsmPart::PlaceAddr(base_p));
                                } else {
                                    // §6.4: Pre-compute indirect parameter field address into private `__asm_addr_k`
                                    let tmp = self.new_temp(Type::I27);
                                    if let PlaceRoot::Local(lid) = tmp.root {
                                        self.addr_taken_temps.insert(lid);
                                    }
                                    self.emit(MirStmt::AddrOf {
                                        dst: tmp,
                                        src: base_p.project(total_off, Type::I27),
                                    });
                                    touched_places.push(tmp);
                                    mir_parts.push(MirAsmPart::IndirectPtrPlace(tmp));
                                }
                            } else if *double_deref {
                                mir_parts.push(MirAsmPart::IndirectPtrPlace(
                                    base_p.project(total_off, Type::I27),
                                ));
                            } else {
                                mir_parts.push(MirAsmPart::PlaceAddr(
                                    base_p.project(total_off, Type::I27),
                                ));
                            }
                        }
                    }
                }
                self.emit(MirStmt::AsmBlock {
                    parts: mir_parts,
                    touched_places,
                });
            }
            TypedStmt::Assign { target, value } => match &target.root {
                TypedPlaceRoot::Var {
                    id,
                    is_global: false,
                } if target.steps.is_empty() && self.drop_flags.contains_key(id) => {
                    let tmp = self.lower_owned_replacement(value);
                    if !self.terminated {
                        self.emit_drop_var_if_live(*id);
                        let dst = self.var_place(*id, false, target.ty);
                        self.emit(MirStmt::Copy { dst, src: tmp });
                        self.emit(MirStmt::ConstBool {
                            dst: self.drop_flags[id],
                            value: true,
                        });
                    }
                }
                _ if self.types.needs_drop(target.ty) => {
                    self.push_temp_scope();
                    let dst = self.lower_typed_place(target);
                    if !self.terminated {
                        let tmp = self.lower_owned_replacement(value);
                        if !self.terminated {
                            self.emit_drop_place(dst, target.ty);
                            self.emit(MirStmt::Copy { dst, src: tmp });
                        }
                    }
                    self.pop_and_drop_cleanup_frame();
                }
                _ => {
                    self.push_temp_scope();
                    let dst = self.lower_typed_place(target);
                    if !self.terminated {
                        let res = self.lower_expr(value, Some(dst));
                        if !self.terminated && res != dst && self.types.width_trits(dst.ty) > 0 {
                            self.emit(MirStmt::Copy { dst, src: res });
                        }
                    }
                    self.pop_and_drop_cleanup_frame();
                }
            },
            TypedStmt::CompoundAssign { target, op, value } => {
                self.push_temp_scope();
                let dst = self.lower_typed_place(target);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return;
                }
                let lhs = if self.expr_may_mutate_place(value, dst) {
                    let pinned = self.new_temp(dst.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: dst,
                    });
                    pinned
                } else {
                    dst
                };
                let rhs = self.lower_expr(value, None);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return;
                }
                if let Type::Vec(vid) = dst.ty {
                    let vdef = self.types.vec_def(vid);
                    if vdef.len > 0 {
                        let out = if self.can_write_vec_op_directly(dst, &[lhs, rhs]) {
                            dst
                        } else {
                            self.new_temp(dst.ty)
                        };
                        self.emit(MirStmt::VecBinary {
                            dst: out,
                            op: *op,
                            lhs,
                            rhs,
                            elem_ty: vdef.elem,
                            len: vdef.len,
                        });
                        if out != dst {
                            self.emit(MirStmt::Copy { dst, src: out });
                        }
                    }
                } else {
                    self.emit(MirStmt::Binary {
                        dst,
                        op: *op,
                        lhs,
                        rhs,
                    });
                }
                self.pop_and_drop_cleanup_frame();
            }
            TypedStmt::If {
                cond,
                then_block,
                else_block,
            } => {
                self.push_temp_scope();
                let c_raw = self.lower_expr(cond, None);
                let c = self.pin_cond_before_temp_drop(c_raw);
                self.pop_and_drop_cleanup_frame();
                if self.terminated {
                    return;
                }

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
                self.push_temp_scope();
                let c_raw = self.lower_expr(cond, None);
                let c = self.pin_cond_before_temp_drop(c_raw);
                self.pop_and_drop_cleanup_frame();
                if self.terminated {
                    return;
                }
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: body_bb,
                    false_bb: exit_bb,
                });

                let loop_depth = self.cleanup_stack.len();
                self.loop_stack.push((cond_bb, exit_bb, loop_depth));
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

                let loop_depth = self.cleanup_stack.len();
                self.loop_stack.push((body_bb, exit_bb, loop_depth));
                self.switch_to(body_bb);
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(body_bb));
                }
                self.loop_stack.pop();

                self.switch_to(exit_bb);
            }
            TypedStmt::For {
                var_id, iter, body, ..
            } => {
                self.push_temp_scope();
                let iter_p = self.lower_expr(iter, None);
                if self.terminated {
                    self.pop_and_drop_cleanup_frame();
                    return;
                }
                if let PlaceRoot::Local(lid) = iter_p.root {
                    if self.temp_locals.contains(&lid) {
                        self.addr_taken_temps.insert(lid);
                    }
                }
                let one = self.word(1);
                let idx_p = self.word(0);
                let (len_p, stride) = match iter.ty {
                    Type::Vec(vid) => {
                        let def = self.types.vec_def(vid);
                        (self.word(i64::from(def.len)), def.elem_width_trits)
                    }
                    Type::List(lid) => (
                        iter_p.project(27, Type::I27),
                        self.types.lists[lid.0].elem_width_trits,
                    ),
                    Type::Slice(sid) => (
                        iter_p.project(27, Type::I27),
                        self.types.slice_def(sid).elem_width_trits,
                    ),
                    _ => unreachable!("checked for iterator"),
                };
                let ptr_lid = self.borrowed_ptr_locals[var_id];
                let ptr_place = Place::local(ptr_lid, Type::I27);

                let cond_bb = self.new_block();
                let body_bb = self.new_block();
                let step_bb = self.new_block();
                let exit_bb = self.new_block();
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(cond_bb);
                let cond_p = self.binary(BinaryOp::Lt, idx_p, len_p, Type::Bool);
                self.set_term(MirTerm::BranchBool {
                    cond: cond_p,
                    true_bb: body_bb,
                    false_bb: exit_bb,
                });

                self.switch_to(body_bb);
                if matches!(iter.ty, Type::Vec(_)) {
                    self.emit(MirStmt::IndexAddr {
                        dst_ptr: ptr_place,
                        base: iter_p,
                        index: idx_p,
                        stride_trits: stride,
                    });
                } else {
                    self.emit(MirStmt::DynamicIndexAddr {
                        dst_ptr: ptr_place,
                        data_addr: iter_p.project(0, Type::I27),
                        index: idx_p,
                        stride_trits: stride,
                    });
                }
                let loop_depth = self.cleanup_stack.len();
                self.loop_stack.push((step_bb, exit_bb, loop_depth));
                self.lower_block(body);
                if !self.terminated {
                    self.set_term(MirTerm::Goto(step_bb));
                }
                self.loop_stack.pop();

                self.switch_to(step_bb);
                self.emit(MirStmt::Binary {
                    dst: idx_p,
                    op: BinaryOp::Add,
                    lhs: idx_p,
                    rhs: one,
                });
                self.set_term(MirTerm::Goto(cond_bb));

                self.switch_to(exit_bb);
                self.pop_and_drop_cleanup_frame();
            }
            TypedStmt::Break => {
                let &(_, break_bb, depth) = self.loop_stack.last().expect("checked loop");
                self.unwind_cleanups_from(depth);
                self.set_term(MirTerm::Goto(break_bb));
            }
            TypedStmt::Continue => {
                let &(cont_bb, _, depth) = self.loop_stack.last().expect("checked loop");
                self.unwind_cleanups_from(depth);
                self.set_term(MirTerm::Goto(cont_bb));
            }
            TypedStmt::Return { value } => {
                self.push_temp_scope();
                if let Some(expr) = value {
                    let dst = if self.func_ret_ty.is_composite() {
                        Place::sret_ptr(self.func_ret_ty)
                    } else {
                        Place::return_slot(expr.ty)
                    };
                    let res = self.lower_expr(expr, Some(dst));
                    if !self.terminated && res != dst && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst, src: res });
                    }
                }
                self.pop_and_drop_cleanup_frame();
                if !self.terminated {
                    self.unwind_cleanups_from(0);
                    self.set_term(MirTerm::Return);
                }
            }
            TypedStmt::Match {
                scrutinee,
                consumes_scrutinee,
                arms,
            } => {
                self.push_temp_scope();
                self.lower_match(scrutinee, *consumes_scrutinee, arms, None);
                self.pop_and_drop_cleanup_frame();
            }
            TypedStmt::Expr(expr) => {
                self.push_temp_scope();
                self.lower_expr(expr, None);
                self.pop_and_drop_cleanup_frame();
            }
        }
    }

    fn lower_owned_replacement(&mut self, value: &TypedExpr) -> Place {
        self.push_temp_scope();
        let tmp = self.new_temp(value.ty);
        let res = self.lower_expr(value, Some(tmp));
        if !self.terminated && res != tmp {
            self.emit(MirStmt::Copy { dst: tmp, src: res });
        }
        self.pop_and_drop_cleanup_frame();
        tmp
    }

    fn lower_match_arm_body(&mut self, arm: &TypedMatchArm, expr_dst: Option<Place>) {
        self.push_lexical_scope(&arm.body.owned_locals);
        for stmt in &arm.body.stmts {
            if self.terminated {
                break;
            }
            self.lower_stmt(stmt);
        }
        if !self.terminated {
            if let (Some(dst), Some(res_expr)) = (expr_dst, &arm.result) {
                self.push_temp_scope();
                let res = self.lower_expr(res_expr, Some(dst));
                if !self.terminated && res != dst {
                    self.emit(MirStmt::Copy { dst, src: res });
                }
                self.pop_and_drop_cleanup_frame();
            }
        }
        self.pop_and_drop_cleanup_frame();
    }

    fn lower_match(
        &mut self,
        scrutinee: &TypedExpr,
        consumes_scrutinee: bool,
        arms: &[TypedMatchArm],
        expr_dst: Option<Place>,
    ) {
        let is_pure_trit = scrutinee.ty == Type::Trit
            && arms
                .iter()
                .all(|a| matches!(a.pattern, TypedPattern::Trit(_) | TypedPattern::Wildcard));

        if is_pure_trit {
            let scr = self.lower_expr(scrutinee, None);
            if self.terminated {
                return;
            }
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
                self.push_lexical_scope(&arm.pattern_owned_locals);
                self.lower_match_arm_body(arm, expr_dst);
                self.pop_and_drop_cleanup_frame();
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

        // General match: evaluate scrutinee once.
        let mut scr = if consumes_scrutinee && self.types.needs_drop(scrutinee.ty) {
            let scr_slot = self.new_temp(scrutinee.ty);
            let res = self.lower_expr(scrutinee, Some(scr_slot));
            if !self.terminated && res != scr_slot {
                self.emit(MirStmt::Copy {
                    dst: scr_slot,
                    src: res,
                });
            }
            scr_slot
        } else {
            self.lower_expr(scrutinee, None)
        };
        if self.terminated {
            return;
        }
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
            self.push_lexical_scope(&arm.pattern_owned_locals);
            match &arm.pattern {
                TypedPattern::EnumVariant { bindings, .. } => {
                    for &(off, bid_opt, bty) in bindings {
                        let src = scr.project(i64::from(off), bty);
                        if let Some(bid) = bid_opt {
                            let dst = self.var_place(bid, false, bty);
                            self.emit(MirStmt::Copy { dst, src });
                            if let Some(&flag) = self.drop_flags.get(&bid) {
                                self.emit(MirStmt::ConstBool {
                                    dst: flag,
                                    value: true,
                                });
                            }
                        }
                    }
                    if consumes_scrutinee {
                        for &(off, bid, bty) in bindings.iter().rev() {
                            if bid.is_none() {
                                self.emit_drop_place(scr.project(i64::from(off), bty), bty);
                            }
                        }
                    }
                }
                _ if consumes_scrutinee && self.types.needs_drop(scr.ty) => {
                    // Wildcard / predicate on owned scrutinee drops unconsumed scrutinee before arm body.
                    self.emit_drop_place(scr, scr.ty);
                }
                _ => {}
            }
            self.lower_match_arm_body(arm, expr_dst);
            self.pop_and_drop_cleanup_frame();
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
        if matches!(src.ty, Type::Ptr(_)) && matches!(target, Type::Ptr(_)) {
            let d = self.new_temp(target);
            self.emit(MirStmt::Copy { dst: d, src });
            return d;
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
                PlaceRoot::Global(_)
                    | PlaceRoot::IndirectParam(_)
                    | PlaceRoot::IndirectLocal(_)
                    | PlaceRoot::SretPtr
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
                PlaceRoot::Global(_)
                    | PlaceRoot::IndirectParam(_)
                    | PlaceRoot::IndirectLocal(_)
                    | PlaceRoot::SretPtr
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
            TypedExprKind::StringLit(_) => false,
            TypedExprKind::StringOp { op, args } => {
                let reads_heap = matches!(
                    op,
                    StringOp::ByteAt
                        | StringOp::Concat
                        | StringOp::Clone
                        | StringOp::Eq
                        | StringOp::Ne
                ) && matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                );
                reads_heap || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::ListOp { op, args, .. } => {
                let reads_heap = matches!(
                    op,
                    ListOp::Sum | ListOp::Push | ListOp::TryPush | ListOp::Pop | ListOp::Clear
                ) && matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                );
                reads_heap || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::NullPtr
            | TypedExprKind::Var { .. } => false,
            TypedExprKind::Try { expr, .. } => self.expr_may_read_place(expr, place),
            TypedExprKind::Move { id } => {
                self.places_may_alias(self.var_place(*id, false, expr.ty), place)
            }
            TypedExprKind::Deref { ptr } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(ptr, place)
            }
            TypedExprKind::PtrOf { place: tp } => typed_place_may_alias(self, tp, place),
            TypedExprKind::PtrOffset { ptr, count, .. } => {
                self.expr_may_read_place(ptr, place) || self.expr_may_read_place(count, place)
            }
            TypedExprKind::PtrAddr { ptr } | TypedExprKind::PtrIsNull { ptr } => {
                self.expr_may_read_place(ptr, place)
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                block_may_read_place(self, block, place)
                    || val
                        .as_ref()
                        .is_some_and(|v| self.expr_may_read_place(v, place))
            }
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::VecRepeat { value: base, .. }
            | TypedExprKind::VecSum { vec: base, .. }
            | TypedExprKind::SpreadSlice { source: base, .. }
            | TypedExprKind::SliceLen { slice: base }
            | TypedExprKind::VecLen { vec: base, .. } => self.expr_may_read_place(base, place),
            TypedExprKind::MakeSlice { elems, .. } | TypedExprKind::VecLit { elems, .. } => {
                elems.iter().any(|e| self.expr_may_read_place(e, place))
            }
            TypedExprKind::Index { target, index, .. } => {
                self.expr_may_read_place(target, place) || self.expr_may_read_place(index, place)
            }
            TypedExprKind::SliceIndex {
                slice: target,
                index,
                ..
            }
            | TypedExprKind::ListIndex { target, index, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(target, place)
                    || self.expr_may_read_place(index, place)
            }
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_may_read_place(e, place)),
            TypedExprKind::EnumConstruct { args, .. } => {
                args.iter().any(|(_, e)| self.expr_may_read_place(e, place))
            }
            TypedExprKind::Cmp3 { lhs, rhs }
            | TypedExprKind::Binary { lhs, rhs, .. }
            | TypedExprKind::VecDot { lhs, rhs, .. }
            | TypedExprKind::VecTDot { lhs, rhs, .. } => {
                self.expr_may_read_place(lhs, place) || self.expr_may_read_place(rhs, place)
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                self.expr_may_read_place(mask, place)
                    || self.expr_may_read_place(neg, place)
                    || self.expr_may_read_place(zero, place)
                    || self.expr_may_read_place(pos, place)
            }
            TypedExprKind::Unary { expr: inner, .. }
            | TypedExprKind::Cast { expr: inner, .. }
            | TypedExprKind::MakeIfaceView { expr: inner, .. } => {
                self.expr_may_read_place(inner, place)
            }
            TypedExprKind::IfaceCall { receiver, args, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self.expr_may_read_place(receiver, place)
                    || args.iter().any(|a| self.expr_may_read_place(a, place))
            }
            TypedExprKind::Call { args, .. } => {
                matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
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
            TypedExprKind::MatchExpr {
                scrutinee, arms, ..
            } => {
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
            // IndirectParam / IndirectLocal / SretPtr might alias a mutable global or var caller slot.
            PlaceRoot::IndirectParam(_)
            | PlaceRoot::IndirectLocal(_)
            | PlaceRoot::SretPtr
            | PlaceRoot::ReturnSlot => false,
        }
    }

    fn argument_may_mutate_place(&self, arg: &TypedExpr, is_var: bool, place: Place) -> bool {
        (is_var
            && self
                .try_expr_place(arg)
                .is_none_or(|p| self.places_may_alias(p, place)))
            || self.expr_may_mutate_place(arg, place)
    }

    fn expr_may_mutate_place(&self, expr: &TypedExpr, place: Place) -> bool {
        if self.place_is_immutable(place) {
            return false;
        }
        match &expr.kind {
            TypedExprKind::StringLit(_) => false,
            TypedExprKind::StringOp { args, .. } => {
                args.iter().any(|a| self.expr_may_mutate_place(a, place))
            }
            TypedExprKind::ListOp { op, args, .. } => {
                let mutates_heap_or_list = matches!(
                    op,
                    ListOp::Push | ListOp::TryPush | ListOp::Pop | ListOp::Clear
                ) && (matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) || self
                    .try_expr_place(&args[0])
                    .is_none_or(|ap| self.places_may_alias(ap, place)));
                mutates_heap_or_list || args.iter().any(|a| self.expr_may_mutate_place(a, place))
            }
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::NullPtr
            | TypedExprKind::Var { .. }
            | TypedExprKind::Move { .. } => false,
            TypedExprKind::Try { .. } => true,
            TypedExprKind::PtrOf { .. } => false,
            TypedExprKind::Deref { ptr }
            | TypedExprKind::PtrAddr { ptr }
            | TypedExprKind::PtrIsNull { ptr } => self.expr_may_mutate_place(ptr, place),
            TypedExprKind::PtrOffset { ptr, count, .. } => {
                self.expr_may_mutate_place(ptr, place) || self.expr_may_mutate_place(count, place)
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                block_may_mutate_place(self, block, place)
                    || val
                        .as_ref()
                        .is_some_and(|v| self.expr_may_mutate_place(v, place))
            }
            TypedExprKind::FieldAccess { base: inner, .. }
            | TypedExprKind::Unary { expr: inner, .. }
            | TypedExprKind::Cast { expr: inner, .. }
            | TypedExprKind::MakeIfaceView { expr: inner, .. }
            | TypedExprKind::VecRepeat { value: inner, .. }
            | TypedExprKind::VecSum { vec: inner, .. }
            | TypedExprKind::SpreadSlice { source: inner, .. }
            | TypedExprKind::SliceLen { slice: inner }
            | TypedExprKind::VecLen { vec: inner, .. } => self.expr_may_mutate_place(inner, place),
            TypedExprKind::MakeSlice { elems, .. } | TypedExprKind::VecLit { elems, .. } => {
                elems.iter().any(|e| self.expr_may_mutate_place(e, place))
            }
            TypedExprKind::Index { target, index, .. }
            | TypedExprKind::SliceIndex {
                slice: target,
                index,
                ..
            }
            | TypedExprKind::ListIndex { target, index, .. } => {
                self.expr_may_mutate_place(target, place)
                    || self.expr_may_mutate_place(index, place)
            }
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_may_mutate_place(e, place)),
            TypedExprKind::EnumConstruct { args, .. } => args
                .iter()
                .any(|(_, e)| self.expr_may_mutate_place(e, place)),
            TypedExprKind::Cmp3 { lhs, rhs }
            | TypedExprKind::Binary { lhs, rhs, .. }
            | TypedExprKind::VecDot { lhs, rhs, .. }
            | TypedExprKind::VecTDot { lhs, rhs, .. } => {
                self.expr_may_mutate_place(lhs, place) || self.expr_may_mutate_place(rhs, place)
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                self.expr_may_mutate_place(mask, place)
                    || self.expr_may_mutate_place(neg, place)
                    || self.expr_may_mutate_place(zero, place)
                    || self.expr_may_mutate_place(pos, place)
            }
            TypedExprKind::Call { func, args } => {
                if matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) {
                    return true;
                }
                let callee_params = &self.func_ios[func.0].params;
                args.iter().zip(callee_params).any(|(arg, (_, is_var, _))| {
                    self.argument_may_mutate_place(arg, *is_var, place)
                })
            }
            TypedExprKind::IfaceCall {
                receiver,
                iface_id,
                method_idx,
                args,
            } => {
                if matches!(
                    place.root,
                    PlaceRoot::Global(_)
                        | PlaceRoot::IndirectParam(_)
                        | PlaceRoot::IndirectLocal(_)
                        | PlaceRoot::SretPtr
                ) {
                    return true;
                }
                let params = &self.types.ifaces[iface_id.0].methods[*method_idx].params;
                self.expr_may_mutate_place(receiver, place)
                    || args.iter().zip(params).any(|(arg, (mode, _))| {
                        self.argument_may_mutate_place(
                            arg,
                            *mode == crate::ast::ParamMode::Var,
                            place,
                        )
                    })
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
            TypedExprKind::MatchExpr {
                scrutinee, arms, ..
            } => {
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
        if self.types.needs_drop(expr.ty) {
            return true;
        }
        match &expr.kind {
            TypedExprKind::StringLit(_) => false,
            TypedExprKind::StringOp { .. }
            | TypedExprKind::ListOp { .. }
            | TypedExprKind::SliceIndex { .. }
            | TypedExprKind::ListIndex { .. } => true,
            TypedExprKind::IntConst(_)
            | TypedExprKind::TritConst(_)
            | TypedExprKind::BoolConst(_)
            | TypedExprKind::FloatConst(_)
            | TypedExprKind::NullPtr
            | TypedExprKind::Var { .. }
            | TypedExprKind::Move { .. } => false,
            TypedExprKind::Deref { .. } => true,
            TypedExprKind::Try { .. } => true,
            TypedExprKind::PtrOf { .. } => false,
            TypedExprKind::PtrOffset { ptr, count, .. } => {
                self.expr_has_control_or_side_effects(ptr)
                    || self.expr_has_control_or_side_effects(count)
            }
            TypedExprKind::PtrAddr { ptr } | TypedExprKind::PtrIsNull { ptr } => {
                self.expr_has_control_or_side_effects(ptr)
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                block_has_control_or_side_effects(self, block)
                    || val
                        .as_ref()
                        .is_some_and(|v| self.expr_has_control_or_side_effects(v))
            }
            TypedExprKind::FieldAccess { base, .. }
            | TypedExprKind::Unary { expr: base, .. }
            | TypedExprKind::MakeIfaceView { expr: base, .. }
            | TypedExprKind::VecRepeat { value: base, .. }
            | TypedExprKind::VecSum { vec: base, .. }
            | TypedExprKind::SpreadSlice { source: base, .. }
            | TypedExprKind::SliceLen { slice: base }
            | TypedExprKind::VecLen { vec: base, .. } => {
                self.expr_has_control_or_side_effects(base)
            }
            TypedExprKind::Cast {
                expr: base,
                from_ty,
                ..
            } => {
                (from_ty.is_float() && expr.ty.is_int())
                    || self.expr_has_control_or_side_effects(base)
            }
            TypedExprKind::MakeSlice { elems, .. } | TypedExprKind::VecLit { elems, .. } => elems
                .iter()
                .any(|e| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::Index {
                target,
                index,
                const_index,
                ..
            } => {
                const_index.is_none()
                    || self.expr_has_control_or_side_effects(target)
                    || self.expr_has_control_or_side_effects(index)
            }
            TypedExprKind::StructLit { fields, .. } => fields
                .iter()
                .any(|(_, e)| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::EnumConstruct { args, .. } => args
                .iter()
                .any(|(_, e)| self.expr_has_control_or_side_effects(e)),
            TypedExprKind::Cmp3 { lhs, rhs }
            | TypedExprKind::VecDot { lhs, rhs, .. }
            | TypedExprKind::VecTDot { lhs, rhs, .. } => {
                self.expr_has_control_or_side_effects(lhs)
                    || self.expr_has_control_or_side_effects(rhs)
            }
            TypedExprKind::Binary { op, lhs, rhs } => {
                let is_int_div_mod = matches!(op, BinaryOp::Div | BinaryOp::Mod)
                    && (lhs.ty.is_int()
                        || matches!(lhs.ty, Type::Vec(vid) if self.types.vec_def(vid).elem.is_int()));
                is_int_div_mod
                    || self.expr_has_control_or_side_effects(lhs)
                    || self.expr_has_control_or_side_effects(rhs)
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                self.expr_has_control_or_side_effects(mask)
                    || self.expr_has_control_or_side_effects(neg)
                    || self.expr_has_control_or_side_effects(zero)
                    || self.expr_has_control_or_side_effects(pos)
            }
            TypedExprKind::Call { .. } | TypedExprKind::IfaceCall { .. } => true,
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
            TypedExprKind::MatchExpr {
                scrutinee, arms, ..
            } => {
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
            TypedExprKind::Try {
                expr: inner,
                result_enum,
                ok_ty,
                err_ty,
                convert_err,
            } => {
                let slot = self.new_temp(Type::Enum(*result_enum));
                let res = self.lower_expr(inner, Some(slot));
                let out = self.alloc_dst(dst, *ok_ty);
                if self.terminated {
                    return out;
                }
                if res != slot {
                    self.emit(MirStmt::Copy {
                        dst: slot,
                        src: res,
                    });
                }
                let ok_tag = self.new_temp(Type::Trit);
                self.emit(MirStmt::ConstTrit {
                    dst: ok_tag,
                    value: -1,
                });
                let cond = self.new_temp(Type::Bool);
                self.emit(MirStmt::Binary {
                    dst: cond,
                    op: BinaryOp::Eq,
                    lhs: slot.project(0, Type::Trit),
                    rhs: ok_tag,
                });
                let ok = self.new_block();
                let err = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond,
                    true_bb: ok,
                    false_bb: err,
                });
                self.switch_to(err);
                let ret = Place::sret_ptr(self.func_ret_ty);
                self.emit(MirStmt::ConstTrit {
                    dst: ret.project(0, Type::Trit),
                    value: 0,
                });
                let written_width = if let Some(from_fn) = convert_err {
                    let from_info = &self.func_ios[from_fn.0];
                    let ret_err_ty = from_info.return_type;
                    let arg_src = slot.project(1, *err_ty);
                    let arg_val = if from_info.params[0].1 || err_ty.is_composite() {
                        CallArg::ByAddr(arg_src)
                    } else {
                        CallArg::ByValue(arg_src)
                    };
                    let err_dst = ret.project(1, ret_err_ty);
                    self.emit(MirStmt::Call {
                        dst: Some(err_dst),
                        func: *from_fn,
                        args: vec![arg_val],
                    });
                    self.types.width_trits(ret_err_ty)
                } else {
                    let width = self.types.width_trits(*err_ty);
                    if width > 0 {
                        self.emit(MirStmt::Copy {
                            dst: ret.project(1, *err_ty),
                            src: slot.project(1, *err_ty),
                        });
                    }
                    width
                };
                let tail = self.types.width_trits(self.func_ret_ty) - 1 - written_width;
                if tail > 0 {
                    self.emit(MirStmt::ZeroRange {
                        dst: ret,
                        offset_trits: i64::from(1 + written_width),
                        len_trits: tail,
                    });
                }
                self.unwind_cleanups_from(0);
                self.set_term(MirTerm::Return);
                self.switch_to(ok);
                if self.types.width_trits(*ok_ty) > 0 {
                    self.emit(MirStmt::Copy {
                        dst: out,
                        src: slot.project(1, *ok_ty),
                    });
                }
                if dst.is_none() {
                    self.register_temp_drop(out, *ok_ty);
                }
                out
            }
            TypedExprKind::StringLit(bytes) => {
                let out = self.alloc_dst(dst, Type::String);
                self.emit(MirStmt::ConstString {
                    dst: out,
                    bytes: bytes.clone(),
                });
                if dst.is_none() {
                    self.register_temp_drop(out, Type::String);
                }
                out
            }
            TypedExprKind::StringOp { op, args } => self.lower_string_op(*op, args, dst, expr.ty),
            TypedExprKind::ListOp { op, list_id, args } => {
                self.lower_list_op(*op, *list_id, args, dst, expr.ty)
            }
            TypedExprKind::MakeSlice { elems, slice_id } => {
                let out = self.alloc_dst(dst, expr.ty);
                let elem = self.types.slice_def(*slice_id).elem;
                let len = elems.len() as u32;
                if len == 0 {
                    self.emit(MirStmt::ConstInt {
                        dst: out.project(0, Type::I27),
                        value: -btvm::core::H,
                    });
                } else {
                    let stride = self.types.width_trits(elem);
                    let storage_ty = if stride == 0 {
                        // Zero-width elements still have an address for method receivers.
                        Type::I27
                    } else {
                        Type::Vec(
                            self.types
                                .find_vec(elem, len)
                                .expect("checked slice pack layout"),
                        )
                    };
                    let buf = self.new_temp(storage_ty);
                    let PlaceRoot::Local(tid) = buf.root else {
                        unreachable!()
                    };
                    self.addr_taken_temps.insert(tid);
                    for (i, e) in elems.iter().enumerate() {
                        // A destination-free read leaves lvalues borrowed and arms the
                        // owning temporary's full-expression cleanup (also on early '?').
                        let value = self.lower_expr(e, None);
                        if self.terminated {
                            return out;
                        }
                        if stride != 0 {
                            self.emit(MirStmt::Copy {
                                dst: buf.project(i as i64 * i64::from(stride), elem),
                                src: value,
                            });
                        }
                    }
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: buf,
                    });
                }
                self.emit(MirStmt::ConstInt {
                    dst: out.project(27, Type::I27),
                    value: i64::from(len),
                });
                out
            }
            TypedExprKind::SpreadSlice { source, slice_id } => {
                let out = self.alloc_dst(dst, Type::Slice(*slice_id));
                let src = if expr_has_addr_place(source) {
                    self.lower_expr_addr_place(source)
                } else {
                    self.lower_expr(source, None)
                };
                if self.terminated {
                    return out;
                }
                match source.ty {
                    Type::Vec(vid) => {
                        let len = self.types.vec_def(vid).len;
                        if len == 0 {
                            self.emit(MirStmt::ConstInt {
                                dst: out.project(0, Type::I27),
                                value: -btvm::core::H,
                            });
                        } else {
                            if let PlaceRoot::Local(tid) = src.root {
                                self.addr_taken_temps.insert(tid);
                            }
                            self.emit(MirStmt::AddrOf {
                                dst: out.project(0, Type::I27),
                                src,
                            });
                        }
                        self.emit(MirStmt::ConstInt {
                            dst: out.project(27, Type::I27),
                            value: i64::from(len),
                        });
                    }
                    Type::List(_) | Type::Slice(_) => {
                        // Lists and slices start with the same (data address, count) pair.
                        self.emit(MirStmt::Copy {
                            dst: out,
                            src: src.project(0, out.ty),
                        });
                    }
                    _ => unreachable!("checked spread source"),
                }
                out
            }
            TypedExprKind::SliceLen { slice } => {
                let out = self.alloc_dst(dst, Type::I27);
                let header = self.lower_expr(slice, None);
                if !self.terminated {
                    self.emit(MirStmt::Copy {
                        dst: out,
                        src: header.project(27, Type::I27),
                    });
                }
                out
            }
            TypedExprKind::ListIndex { .. } | TypedExprKind::SliceIndex { .. } => {
                let src = self.lower_expr_addr_place(expr);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if let Some(d) = dst {
                    if d != src && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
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
            TypedExprKind::NullPtr => {
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstInt {
                    dst: d,
                    value: -btvm::core::H,
                });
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
            TypedExprKind::Move { id } => {
                let src = self.var_place(*id, false, expr.ty);
                if let Some(&flag) = self.drop_flags.get(id) {
                    self.emit(MirStmt::ConstBool {
                        dst: flag,
                        value: false,
                    });
                }
                if let Some(d) = dst {
                    if d != src && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else if self.types.needs_drop(expr.ty) {
                    let tmp = self.new_temp(expr.ty);
                    self.emit(MirStmt::Copy { dst: tmp, src });
                    self.register_temp_drop(tmp, expr.ty);
                    tmp
                } else {
                    src
                }
            }
            TypedExprKind::Deref { ptr } => {
                let raw_ptr = self.lower_expr(ptr, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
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
                let src = Place::indirect_local(ptr_lid, expr.ty);
                if let Some(d) = dst {
                    if self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    let out = self.new_temp(expr.ty);
                    if self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: out, src });
                    }
                    out
                }
            }
            TypedExprKind::PtrOf { place } => {
                let target_p = self.lower_typed_place(place);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if let PlaceRoot::Local(lid) = target_p.root {
                    if self.temp_locals.contains(&lid) {
                        self.addr_taken_temps.insert(lid);
                    }
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::AddrOf {
                    dst: d,
                    src: target_p,
                });
                d
            }
            TypedExprKind::PtrOffset {
                ptr,
                count,
                elem_width_trits,
            } => {
                let mut p = self.lower_expr(ptr, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(count, p) {
                    let pinned = self.new_temp(p.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: p,
                    });
                    p = pinned;
                }
                let c = self.lower_expr(count, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::PtrOffset {
                    dst: d,
                    ptr: p,
                    count: c,
                    stride_trits: *elem_width_trits,
                });
                d
            }
            TypedExprKind::PtrAddr { ptr } => {
                let p = self.lower_expr(ptr, dst);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if let Some(d) = dst {
                    if p != d {
                        self.emit(MirStmt::Copy { dst: d, src: p });
                    }
                    d
                } else {
                    p
                }
            }
            TypedExprKind::PtrIsNull { ptr } => {
                let p = self.lower_expr(ptr, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let neg_h = self.new_temp(Type::I27);
                self.emit(MirStmt::ConstInt {
                    dst: neg_h,
                    value: -btvm::core::H,
                });
                let d = self.alloc_dst(dst, Type::Bool);
                self.emit(MirStmt::Binary {
                    dst: d,
                    op: BinaryOp::Eq,
                    lhs: p,
                    rhs: neg_h,
                });
                d
            }
            TypedExprKind::UnsafeBlock { block, val } => {
                self.push_lexical_scope(&block.owned_locals);
                for stmt in &block.stmts {
                    if self.terminated {
                        break;
                    }
                    self.lower_stmt(stmt);
                }
                let out = if let Some(val_expr) = val {
                    let d = self.alloc_dst(dst, expr.ty);
                    if !self.terminated {
                        self.push_temp_scope();
                        let v = self.lower_expr(val_expr, Some(d));
                        if !self.terminated && v != d && self.types.width_trits(expr.ty) > 0 {
                            self.emit(MirStmt::Copy { dst: d, src: v });
                        }
                        self.pop_and_drop_cleanup_frame();
                    }
                    d
                } else {
                    Place::return_slot(Type::Unit)
                };
                self.pop_and_drop_cleanup_frame();
                if !self.terminated && dst.is_none() && need_place {
                    self.register_temp_drop(out, expr.ty);
                }
                out
            }
            TypedExprKind::FieldAccess {
                base, offset_trits, ..
            } => {
                let base_place = if let Some(bp) = self.try_expr_place(base) {
                    bp
                } else {
                    self.lower_expr(base, None)
                };
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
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
                let pg = self.begin_partial_group();
                let mut completed = true;
                for (off, fexpr) in fields {
                    let fdst = d.project(i64::from(*off), fexpr.ty);
                    let res = self.lower_expr(fexpr, Some(fdst));
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if res != fdst {
                        self.emit(MirStmt::Copy {
                            dst: fdst,
                            src: res,
                        });
                    }
                    self.arm_partial_drop(pg, fdst, fexpr.ty);
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                if completed && !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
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
                let pg = self.begin_partial_group();
                let mut completed = true;
                for (off, aexpr) in args {
                    let adst = d.project(i64::from(*off), aexpr.ty);
                    let res = self.lower_expr(aexpr, Some(adst));
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if res != adst {
                        self.emit(MirStmt::Copy {
                            dst: adst,
                            src: res,
                        });
                    }
                    self.arm_partial_drop(pg, adst, aexpr.ty);
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                let tail_len = edef.max_payload_width_trits - vdef.payload_width_trits;
                if completed && !self.terminated && tail_len > 0 {
                    let tail_off = i64::from(edef.payload_offset_trits + vdef.payload_width_trits);
                    self.emit(MirStmt::ZeroRange {
                        dst: d,
                        offset_trits: tail_off,
                        len_trits: tail_len,
                    });
                }
                if completed && !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::VecLit { vec_id, elems } => {
                if elems.is_empty() {
                    return self.alloc_dst(dst, expr.ty);
                }
                let elem_w = self.types.vec_def(*vec_id).elem_width_trits;
                let d = match dst {
                    Some(cand)
                        if self.is_temp_place(cand)
                            || !elems.iter().any(|e| {
                                self.expr_may_read_place(e, cand)
                                    || self.expr_may_mutate_place(e, cand)
                                    || self.expr_has_control_or_side_effects(e)
                            }) =>
                    {
                        cand
                    }
                    Some(_) | None => self.new_temp(expr.ty),
                };
                let pg = self.begin_partial_group();
                let mut completed = true;
                for (i, e) in elems.iter().enumerate() {
                    let edst = d.project(i64::from(i as u32 * elem_w), e.ty);
                    let res = self.lower_expr(e, Some(edst));
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if res != edst && self.types.width_trits(e.ty) > 0 {
                        self.emit(MirStmt::Copy {
                            dst: edst,
                            src: res,
                        });
                    }
                    self.arm_partial_drop(pg, edst, e.ty);
                }
                self.disarm_partial_group(pg, completed && !self.terminated);
                if completed && !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::VecRepeat { vec_id, value, len } => {
                let vdef = self.types.vec_def(*vec_id);
                if *len == 0 {
                    let _ = self.lower_expr(value, None);
                    return self.alloc_dst(dst, expr.ty);
                }
                match &value.kind {
                    TypedExprKind::IntConst(v) => {
                        let d = self.alloc_dst(dst, expr.ty);
                        self.emit(MirStmt::VecFillConstInt {
                            dst: d,
                            value: *v,
                            elem_ty: vdef.elem,
                            len: *len,
                        });
                        d
                    }
                    TypedExprKind::TritConst(v) => {
                        let d = self.alloc_dst(dst, expr.ty);
                        self.emit(MirStmt::VecFillConstTrit {
                            dst: d,
                            value: *v,
                            len: *len,
                        });
                        d
                    }
                    TypedExprKind::BoolConst(v) => {
                        let d = self.alloc_dst(dst, expr.ty);
                        self.emit(MirStmt::VecFillConstBool {
                            dst: d,
                            value: *v,
                            len: *len,
                        });
                        d
                    }
                    _ => {
                        let d = match dst {
                            Some(cand)
                                if self.is_temp_place(cand)
                                    || (!self.expr_may_read_place(value, cand)
                                        && !self.expr_may_mutate_place(value, cand)
                                        && !self.expr_has_control_or_side_effects(value)) =>
                            {
                                cand
                            }
                            _ => self.new_temp(expr.ty),
                        };
                        if *len == 1 && self.types.needs_drop(vdef.elem) {
                            let res = self.lower_expr(value, Some(d.project(0, vdef.elem)));
                            if self.terminated {
                                return d;
                            }
                            if res != d.project(0, vdef.elem)
                                && self.types.width_trits(vdef.elem) > 0
                            {
                                self.emit(MirStmt::Copy {
                                    dst: d.project(0, vdef.elem),
                                    src: res,
                                });
                            }
                        } else {
                            let elem_p = self.lower_expr(value, None);
                            if self.terminated {
                                return d;
                            }
                            self.emit(MirStmt::VecRepeatCopy {
                                dst: d,
                                elem: elem_p,
                                elem_width_trits: vdef.elem_width_trits,
                                len: *len,
                            });
                        }
                        if dst.is_none() {
                            self.register_temp_drop(d, expr.ty);
                        }
                        d
                    }
                }
            }
            TypedExprKind::Index {
                target,
                index,
                len,
                elem_width_trits,
                const_index,
            } => {
                let mut base_p = if let Some(bp) = self.try_expr_place(target) {
                    bp
                } else {
                    self.lower_expr(target, None)
                };
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let src = if let Some(k) = const_index {
                    base_p.project(i64::from(k * elem_width_trits), expr.ty)
                } else {
                    if !self.types.is_move(base_p.ty) && self.expr_may_mutate_place(index, base_p) {
                        let pinned = self.new_temp(base_p.ty);
                        self.emit(MirStmt::Copy {
                            dst: pinned,
                            src: base_p,
                        });
                        base_p = pinned;
                    }
                    let idx_p = self.lower_expr(index, None);
                    if self.terminated {
                        return self.alloc_dst(dst, expr.ty);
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
                };
                if let Some(d) = dst {
                    if d != src && self.types.width_trits(expr.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
                    d
                } else {
                    src
                }
            }
            TypedExprKind::VecSum { vec, vec_id } => {
                let vdef = self.types.vec_def(*vec_id);
                let src = self.lower_expr(vec, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::VecSum {
                    dst: d,
                    src,
                    elem_ty: vdef.elem,
                    len: vdef.len,
                });
                d
            }
            TypedExprKind::VecLen { vec, len } => {
                if self.expr_has_control_or_side_effects(vec) {
                    let _ = self.lower_expr(vec, None);
                    if self.terminated {
                        return self.alloc_dst(dst, expr.ty);
                    }
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::ConstInt {
                    dst: d,
                    value: i64::from(*len),
                });
                d
            }
            TypedExprKind::VecDot { lhs, rhs, vec_id } => {
                let vdef = self.types.vec_def(*vec_id);
                let mut l = self.lower_expr(lhs, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r = self.lower_expr(rhs, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::VecDot {
                    dst: d,
                    lhs: l,
                    rhs: r,
                    elem_ty: vdef.elem,
                    len: vdef.len,
                });
                d
            }
            TypedExprKind::VecTDot {
                lhs,
                rhs,
                int_vec_id,
                int_is_lhs,
            } => {
                let vdef = self.types.vec_def(*int_vec_id);
                let mut l = self.lower_expr(lhs, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r = self.lower_expr(rhs, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let (int_vec, trit_vec) = if *int_is_lhs { (l, r) } else { (r, l) };
                let d = self.alloc_dst(dst, expr.ty);
                self.emit(MirStmt::VecTDot {
                    dst: d,
                    int_vec,
                    trit_vec,
                    elem_ty: vdef.elem,
                    len: vdef.len,
                });
                d
            }
            TypedExprKind::VecSelect3 {
                mask,
                neg,
                zero,
                pos,
                vec_id,
            } => {
                let vdef = self.types.vec_def(*vec_id);
                let mut m = self.lower_expr(mask, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(neg, m)
                    || self.expr_may_mutate_place(zero, m)
                    || self.expr_may_mutate_place(pos, m)
                {
                    let pinned = self.new_temp(m.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: m,
                    });
                    m = pinned;
                }
                let mut n = self.lower_expr(neg, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(zero, n) || self.expr_may_mutate_place(pos, n) {
                    let pinned = self.new_temp(n.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: n,
                    });
                    n = pinned;
                }
                let mut z = self.lower_expr(zero, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                if self.expr_may_mutate_place(pos, z) {
                    let pinned = self.new_temp(z.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: z,
                    });
                    z = pinned;
                }
                let p = self.lower_expr(pos, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let d = self.alloc_dst(dst, expr.ty);
                if vdef.len > 0 {
                    let target = if self.can_write_vec_op_directly(d, &[m, n, z, p]) {
                        d
                    } else {
                        self.new_temp(d.ty)
                    };
                    self.emit(MirStmt::VecSelect3 {
                        dst: target,
                        mask: m,
                        neg: n,
                        zero: z,
                        pos: p,
                        elem_ty: vdef.elem,
                        len: vdef.len,
                    });
                    if target != d && self.types.width_trits(d.ty) > 0 {
                        self.emit(MirStmt::Copy {
                            dst: d,
                            src: target,
                        });
                    }
                }
                d
            }
            TypedExprKind::Cmp3 { lhs, rhs } => {
                let d = self.alloc_dst(dst, expr.ty);
                let mut l = self.lower_expr(lhs, None);
                if self.terminated {
                    return d;
                }
                if self.expr_may_mutate_place(rhs, l) {
                    let pinned = self.new_temp(l.ty);
                    self.emit(MirStmt::Copy {
                        dst: pinned,
                        src: l,
                    });
                    l = pinned;
                }
                let r = self.lower_expr(rhs, None);
                if self.terminated {
                    return d;
                }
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
                if self.terminated {
                    return d;
                }
                if let Type::Vec(vid) = expr.ty {
                    let vdef = self.types.vec_def(vid);
                    if vdef.len > 0 {
                        let target = if self.can_write_vec_op_directly(d, &[src]) {
                            d
                        } else {
                            self.new_temp(d.ty)
                        };
                        self.emit(MirStmt::VecUnary {
                            dst: target,
                            op: *op,
                            src,
                            elem_ty: vdef.elem,
                            len: vdef.len,
                        });
                        if target != d {
                            self.emit(MirStmt::Copy {
                                dst: d,
                                src: target,
                            });
                        }
                    }
                } else {
                    self.emit(MirStmt::Unary {
                        dst: d,
                        op: *op,
                        src,
                    });
                }
                d
            }
            TypedExprKind::Binary { op, lhs, rhs } => {
                if *op == BinaryOp::BoolAnd || *op == BinaryOp::BoolOr {
                    let d = self.alloc_dst(dst, expr.ty);
                    let l_place = self.lower_expr(lhs, None);
                    if self.terminated {
                        return d;
                    }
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
                    if !self.terminated {
                        if r_place != d {
                            self.emit(MirStmt::Copy {
                                dst: d,
                                src: r_place,
                            });
                        }
                        self.set_term(MirTerm::Goto(join_bb));
                    }
                    self.switch_to(join_bb);
                    return d;
                }

                // Unit-only enum == / != compares tag slots directly.
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                    if let Type::Enum(eid) = lhs.ty {
                        let tag_ty = self.types.enums[eid.0].tag_ty;
                        let d = self.alloc_dst(dst, expr.ty);
                        let mut l_enum = self.lower_expr(lhs, None);
                        if self.terminated {
                            return d;
                        }
                        if self.expr_may_mutate_place(rhs, l_enum) {
                            let pinned = self.new_temp(l_enum.ty);
                            self.emit(MirStmt::Copy {
                                dst: pinned,
                                src: l_enum,
                            });
                            l_enum = pinned;
                        }
                        let r_enum = self.lower_expr(rhs, None);
                        if self.terminated {
                            return d;
                        }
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
                        TypedExprKind::Var { .. }
                            | TypedExprKind::FieldAccess { .. }
                            | TypedExprKind::Index { .. }
                    ) {
                    Some(d)
                } else {
                    None
                };
                let mut l = self.lower_expr(lhs, l_dst);
                if self.terminated {
                    return d;
                }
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
                        TypedExprKind::Var { .. }
                            | TypedExprKind::FieldAccess { .. }
                            | TypedExprKind::Index { .. }
                    ) {
                    Some(d)
                } else {
                    None
                };
                let r = self.lower_expr(rhs, r_dst);
                if self.terminated {
                    return d;
                }
                if let Type::Vec(vid) = expr.ty {
                    let vdef = self.types.vec_def(vid);
                    if vdef.len > 0 {
                        let target = if self.can_write_vec_op_directly(d, &[l, r]) {
                            d
                        } else {
                            self.new_temp(d.ty)
                        };
                        self.emit(MirStmt::VecBinary {
                            dst: target,
                            op: *op,
                            lhs: l,
                            rhs: r,
                            elem_ty: vdef.elem,
                            len: vdef.len,
                        });
                        if target != d {
                            self.emit(MirStmt::Copy {
                                dst: d,
                                src: target,
                            });
                        }
                    }
                } else {
                    self.emit(MirStmt::Binary {
                        dst: d,
                        op: *op,
                        lhs: l,
                        rhs: r,
                    });
                }
                d
            }
            TypedExprKind::Cast {
                kind: _,
                expr: inner,
                from_ty,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                let to_ty = expr.ty;
                if *from_ty == to_ty
                    || matches!((from_ty, to_ty), (Type::IfaceView(..), Type::IfaceView(..)))
                {
                    let inner_dst =
                        if !self.is_temp_place(d) && self.expr_has_control_or_side_effects(inner) {
                            None
                        } else {
                            Some(d)
                        };
                    let s = self.lower_expr(inner, inner_dst);
                    if self.terminated {
                        return d;
                    }
                    if s != d {
                        self.emit(MirStmt::Copy { dst: d, src: s });
                    }
                    return d;
                }
                let src = self.lower_expr(inner, None);
                if self.terminated {
                    return d;
                }
                if *from_ty == Type::Bool && to_ty == Type::Trit {
                    self.emit(MirStmt::BoolToTrit { dst: d, src });
                } else if (matches!(from_ty, Type::Ptr(_))
                    && (to_ty == Type::I27 || matches!(to_ty, Type::Ptr(_))))
                    || (*from_ty == Type::I27 && matches!(to_ty, Type::Ptr(_)))
                {
                    if src != d {
                        self.emit(MirStmt::Copy { dst: d, src });
                    }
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
            TypedExprKind::MakeIfaceView {
                expr: inner,
                vtable_id,
                is_var,
            } => {
                let out = self.alloc_dst(dst, expr.ty);
                if *is_var || expr_has_addr_place(inner) {
                    let addr_p = self.lower_expr_addr_place(inner);
                    if self.terminated {
                        return out;
                    }
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: addr_p,
                    });
                } else {
                    let tmp = self.new_temp(inner.ty);
                    if let PlaceRoot::Local(tid) = tmp.root {
                        self.addr_taken_temps.insert(tid);
                    }
                    let val = self.lower_expr(inner, Some(tmp));
                    if self.terminated {
                        return out;
                    }
                    if val != tmp && self.types.width_trits(inner.ty) > 0 {
                        self.emit(MirStmt::Copy { dst: tmp, src: val });
                    }
                    self.register_temp_drop(tmp, inner.ty);
                    self.emit(MirStmt::AddrOf {
                        dst: out.project(0, Type::I27),
                        src: tmp,
                    });
                }
                self.emit(MirStmt::VtableAddr {
                    dst: out.project(27, Type::I27),
                    vtable_id: *vtable_id,
                });
                out
            }
            TypedExprKind::IfaceCall {
                receiver,
                iface_id,
                method_idx,
                args,
            } => {
                let layout = compute_iface_call_layout(self.types, *iface_id, *method_idx);
                let mut recv_p = self.lower_expr(receiver, None);
                if self.terminated {
                    return self.alloc_dst(dst, expr.ty);
                }
                let params = &self.types.ifaces[iface_id.0].methods[*method_idx].params;
                if !self.is_temp_place(recv_p)
                    && args.iter().zip(params).any(|(arg, (mode, _))| {
                        self.argument_may_mutate_place(
                            arg,
                            *mode == crate::ast::ParamMode::Var,
                            recv_p,
                        )
                    })
                {
                    let snapshot = self.new_temp(receiver.ty);
                    self.emit(MirStmt::Copy {
                        dst: snapshot,
                        src: recv_p,
                    });
                    recv_p = snapshot;
                }
                let pg = self.begin_partial_group();
                let mut completed = true;
                let mut arg_entries: Vec<(Place, bool)> = Vec::with_capacity(args.len());
                for (i, (arg, mp)) in args.iter().zip(&layout.params).enumerate() {
                    let is_var = params[i].0 == crate::ast::ParamMode::Var;
                    let is_move = params[i].0 == crate::ast::ParamMode::Move;
                    let is_indirect = mp.is_indirect;
                    let mut p = if is_var {
                        self.lower_expr_addr_place(arg)
                    } else if is_move && self.types.needs_drop(mp.ty) {
                        let move_tmp = self.new_temp(mp.ty);
                        let res = self.lower_expr(arg, Some(move_tmp));
                        if self.terminated {
                            completed = false;
                            break;
                        }
                        if res != move_tmp && self.types.width_trits(mp.ty) > 0 {
                            self.emit(MirStmt::Copy {
                                dst: move_tmp,
                                src: res,
                            });
                        }
                        self.arm_partial_drop(pg, move_tmp, mp.ty);
                        move_tmp
                    } else {
                        self.lower_expr(arg, None)
                    };
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if !is_var
                        && !is_move
                        && !self.types.is_move(p.ty)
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

                self.disarm_partial_group(pg, completed && !self.terminated);
                if !completed || self.terminated {
                    return self.alloc_dst(dst, expr.ty);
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

                if layout.has_sret {
                    let safe_dst = dst.filter(|&cand| {
                        self.is_temp_place(cand)
                            || (!matches!(
                                cand.root,
                                PlaceRoot::Global(_)
                                    | PlaceRoot::IndirectParam(_)
                                    | PlaceRoot::IndirectLocal(_)
                            ) && !self.expr_may_read_place(receiver, cand)
                                && !self.expr_may_mutate_place(receiver, cand)
                                && !self.places_may_alias(recv_p, cand)
                                && !args.iter().any(|a| {
                                    self.expr_may_read_place(a, cand)
                                        || self.expr_may_mutate_place(a, cand)
                                })
                                && !arg_entries
                                    .iter()
                                    .any(|&(ap, _)| self.places_may_alias(ap, cand)))
                    });
                    let sret_dst = match safe_dst {
                        Some(d) => d,
                        None => self.new_temp(layout.return_type),
                    };
                    self.emit(MirStmt::IfaceCall {
                        dst: Some(sret_dst),
                        receiver: recv_p,
                        iface_id: *iface_id,
                        method_idx: *method_idx,
                        args: call_args,
                    });
                    if dst.is_none() {
                        self.register_temp_drop(sret_dst, layout.return_type);
                    }
                    sret_dst
                } else {
                    let call_dst = if layout.return_type == Type::Unit {
                        None
                    } else if need_place {
                        Some(self.alloc_dst(dst, expr.ty))
                    } else {
                        None
                    };
                    self.emit(MirStmt::IfaceCall {
                        dst: call_dst,
                        receiver: recv_p,
                        iface_id: *iface_id,
                        method_idx: *method_idx,
                        args: call_args,
                    });
                    call_dst.unwrap_or(Place::return_slot(Type::Unit))
                }
            }
            TypedExprKind::Call { func, args } => {
                let callee_info = &self.func_ios[func.0];
                let ret_ty = callee_info.return_type;
                let callee_params = &callee_info.params;

                let pg = self.begin_partial_group();
                let mut completed = true;
                let mut arg_entries: Vec<(Place, bool)> = Vec::with_capacity(args.len());
                for (i, (arg, &(pty, is_var, is_move))) in
                    args.iter().zip(callee_params).enumerate()
                {
                    let is_indirect = is_var || pty.is_composite();
                    // Composite `self` borrows the receiver's storage, including
                    // when it is reached through a pointer.
                    let borrow_self =
                        i == 0 && callee_info.has_self && pty.is_composite() && !is_move;
                    let mut p = if is_var || (borrow_self && expr_has_addr_place(arg)) {
                        self.lower_expr_addr_place(arg)
                    } else if is_move && self.types.needs_drop(pty) {
                        let move_tmp = self.new_temp(pty);
                        let res = self.lower_expr(arg, Some(move_tmp));
                        if self.terminated {
                            completed = false;
                            break;
                        }
                        if res != move_tmp && self.types.width_trits(pty) > 0 {
                            self.emit(MirStmt::Copy {
                                dst: move_tmp,
                                src: res,
                            });
                        }
                        self.arm_partial_drop(pg, move_tmp, pty);
                        move_tmp
                    } else {
                        self.lower_expr(arg, None)
                    };
                    if self.terminated {
                        completed = false;
                        break;
                    }
                    if !is_var
                        && !is_move
                        && !borrow_self
                        && !self.types.is_move(p.ty)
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

                self.disarm_partial_group(pg, completed && !self.terminated);
                if !completed || self.terminated {
                    return self.alloc_dst(dst, expr.ty);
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
                                PlaceRoot::Global(_)
                                    | PlaceRoot::IndirectParam(_)
                                    | PlaceRoot::IndirectLocal(_)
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
                    if dst.is_none() {
                        self.register_temp_drop(sret_dst, ret_ty);
                    }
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
                if self.terminated {
                    return d;
                }
                let then_bb = self.new_block();
                let else_bb = self.new_block();
                let join_bb = self.new_block();
                self.set_term(MirTerm::BranchBool {
                    cond: c,
                    true_bb: then_bb,
                    false_bb: else_bb,
                });

                let mut any_falls = false;
                for (bb, blk, val_e) in [
                    (then_bb, then_block, then_val),
                    (else_bb, else_block, else_val),
                ] {
                    self.switch_to(bb);
                    self.push_lexical_scope(&blk.owned_locals);
                    for s in &blk.stmts {
                        if self.terminated {
                            break;
                        }
                        self.lower_stmt(s);
                    }
                    if !self.terminated {
                        self.push_temp_scope();
                        let v = self.lower_expr(val_e, Some(d));
                        if !self.terminated && v != d && self.types.width_trits(expr.ty) > 0 {
                            self.emit(MirStmt::Copy { dst: d, src: v });
                        }
                        self.pop_and_drop_cleanup_frame();
                    }
                    self.pop_and_drop_cleanup_frame();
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
                if !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
            TypedExprKind::MatchExpr {
                scrutinee,
                consumes_scrutinee,
                arms,
            } => {
                let d = self.alloc_dst(dst, expr.ty);
                self.lower_match(scrutinee, *consumes_scrutinee, arms, Some(d));
                if !self.terminated && dst.is_none() {
                    self.register_temp_drop(d, expr.ty);
                }
                d
            }
        }
    }
}

fn block_may_read_place(ctx: &LowerCtx<'_>, block: &TypedBlock, place: Place) -> bool {
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { target, value } => {
                let deref_reads = match &target.root {
                    TypedPlaceRoot::Deref(p) => ctx.expr_may_read_place(p, place),
                    TypedPlaceRoot::Var { .. } => false,
                };
                if deref_reads
                    || target.steps.iter().any(|s| match s {
                        TypedPlaceStep::DynamicIndex { index, .. }
                        | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                            ctx.expr_may_read_place(index, place)
                        }
                        TypedPlaceStep::StaticOffset(_) => false,
                    })
                    || ctx.expr_may_read_place(value, place)
                {
                    return true;
                }
            }
            TypedStmt::CompoundAssign { target, value, .. } => {
                if typed_place_may_alias(ctx, target, place)
                    || target.steps.iter().any(|s| match s {
                        TypedPlaceStep::DynamicIndex { index, .. }
                        | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                            ctx.expr_may_read_place(index, place)
                        }
                        TypedPlaceStep::StaticOffset(_) => false,
                    })
                    || ctx.expr_may_read_place(value, place)
                {
                    return true;
                }
            }
            TypedStmt::Expr(value) => {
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
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                if block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::For { iter, body, .. } => {
                if ctx.expr_may_read_place(iter, place) || block_may_read_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::Asm { .. } => return true,
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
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

fn typed_place_may_alias(ctx: &LowerCtx<'_>, target: &TypedPlace, place: Place) -> bool {
    let base_ty = target.ty;
    let base = match &target.root {
        TypedPlaceRoot::Var { id, is_global } => ctx.var_place(*id, *is_global, base_ty),
        TypedPlaceRoot::Deref(_) => {
            return matches!(
                place.root,
                PlaceRoot::Global(_)
                    | PlaceRoot::IndirectParam(_)
                    | PlaceRoot::IndirectLocal(_)
                    | PlaceRoot::SretPtr
            );
        }
    };
    let has_dyn = target.steps.iter().any(|s| {
        matches!(
            s,
            TypedPlaceStep::DynamicIndex { .. } | TypedPlaceStep::ListDynamicIndex { .. }
        )
    });
    if !has_dyn {
        let mut off = 0i64;
        for s in &target.steps {
            if let TypedPlaceStep::StaticOffset(d) = s {
                off += i64::from(*d);
            }
        }
        return ctx.places_may_alias(base.project(off, target.ty), place);
    }
    base.root == place.root
        || matches!(
            (base.root, place.root),
            (
                PlaceRoot::Global(_),
                PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr
            ) | (
                PlaceRoot::IndirectParam(_) | PlaceRoot::SretPtr,
                PlaceRoot::Global(_)
            ) | (PlaceRoot::IndirectLocal(_), _)
                | (_, PlaceRoot::IndirectLocal(_))
        )
}

fn block_may_mutate_place(ctx: &LowerCtx<'_>, block: &TypedBlock, place: Place) -> bool {
    if (!block.owned_locals.is_empty()
        || block
            .stmts
            .iter()
            .any(|s| matches!(s, TypedStmt::Expr(e) if ctx.types.needs_drop(e.ty))))
        && matches!(
            place.root,
            PlaceRoot::Global(_)
                | PlaceRoot::IndirectParam(_)
                | PlaceRoot::IndirectLocal(_)
                | PlaceRoot::SretPtr
        )
    {
        return true;
    }
    for stmt in &block.stmts {
        match stmt {
            TypedStmt::Assign { target, value }
            | TypedStmt::CompoundAssign { target, value, .. } => {
                let deref_mut = match &target.root {
                    TypedPlaceRoot::Deref(p) => ctx.expr_may_mutate_place(p, place),
                    TypedPlaceRoot::Var { .. } => false,
                };
                if deref_mut
                    || typed_place_may_alias(ctx, target, place)
                    || target.steps.iter().any(|s| match s {
                        TypedPlaceStep::DynamicIndex { index, .. }
                        | TypedPlaceStep::ListDynamicIndex { index, .. } => {
                            ctx.expr_may_mutate_place(index, place)
                        }
                        TypedPlaceStep::StaticOffset(_) => false,
                    })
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
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                if block_may_mutate_place(ctx, body, place) {
                    return true;
                }
            }
            TypedStmt::For { iter, body, .. } => {
                if ctx.expr_may_mutate_place(iter, place)
                    || block_may_mutate_place(ctx, body, place)
                {
                    return true;
                }
            }
            TypedStmt::Asm { .. } => return true,
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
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
            | TypedStmt::CompoundAssign { .. }
            | TypedStmt::Asm { .. }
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
            TypedStmt::Loop { body } | TypedStmt::Unsafe(body) => {
                if block_has_control_or_side_effects(ctx, body) {
                    return true;
                }
            }
            TypedStmt::For { iter, body, .. } => {
                if ctx.expr_has_control_or_side_effects(iter)
                    || block_has_control_or_side_effects(ctx, body)
                {
                    return true;
                }
            }
            TypedStmt::Match {
                scrutinee, arms, ..
            } => {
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

/// Computes backward liveness & interference across CFG blocks for dead compiler temp slots,
/// packing non-interfering temp slots into overlapping stack offsets.
fn pack_temp_slots(
    func: &mut MirFunc,
    types: &TypeRegistry,
    temp_locals: &HashSet<LocalId>,
    addr_taken_temps: &HashSet<LocalId>,
) {
    let n_locals = func.locals.len();
    let mut reusable = vec![false; n_locals];
    let mut fixed_locals_trits = 0i64;
    let mut packable_ids = Vec::new();

    for local in &mut func.locals {
        let w = i64::from(types.width_trits(local.ty));
        let is_reusable =
            w > 0 && temp_locals.contains(&local.id) && !addr_taken_temps.contains(&local.id);
        if is_reusable {
            reusable[local.id.0] = true;
            packable_ids.push((w, local.id));
        } else {
            fixed_locals_trits += w;
            local.fp_neg_offset = fixed_locals_trits;
        }
    }

    if packable_ids.is_empty() {
        func.locals_trits = fixed_locals_trits;
        return;
    }

    let add_read = |p: Place, uses: &mut Vec<usize>| match p.root {
        PlaceRoot::Local(lid) | PlaceRoot::IndirectLocal(lid) if reusable[lid.0] => {
            uses.push(lid.0);
        }
        _ => {}
    };
    let add_write =
        |dst: Place, force_partial: bool, uses: &mut Vec<usize>, defs: &mut Vec<usize>| {
            if let PlaceRoot::IndirectLocal(lid) = dst.root {
                if reusable[lid.0] {
                    uses.push(lid.0);
                }
                return;
            }
            if let PlaceRoot::Local(lid) = dst.root {
                if reusable[lid.0] {
                    let full_w = types.width_trits(func.locals[lid.0].ty);
                    let dst_w = types.width_trits(dst.ty);
                    let is_full =
                        !force_partial && dst.offset_trits == 0 && dst_w == full_w && dst_w > 0;
                    defs.push(lid.0);
                    if !is_full {
                        uses.push(lid.0);
                    }
                }
            }
        };

    let collect_stmt_io = |stmt: &MirStmt| -> (Vec<usize>, Vec<usize>) {
        let mut uses = Vec::new();
        let mut defs = Vec::new();

        match stmt {
            MirStmt::LifetimeStart(lid) => {
                if reusable[lid.0] {
                    defs.push(lid.0);
                }
            }
            MirStmt::AddrOf { dst, src } => {
                add_read(*src, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::PtrOffset {
                dst, ptr, count, ..
            } => {
                add_read(*ptr, &mut uses);
                add_read(*count, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::AsmBlock { touched_places, .. } => {
                for &p in touched_places {
                    add_read(p, &mut uses);
                    add_write(p, true, &mut uses, &mut defs);
                }
            }
            MirStmt::BoundsCheck { index, .. } => add_read(*index, &mut uses),
            MirStmt::DynamicBoundsCheck { index, len } => {
                add_read(*index, &mut uses);
                add_read(*len, &mut uses);
            }
            MirStmt::CopyDynamic {
                dst_addr,
                src_addr,
                len_trits,
            } => {
                for p in [dst_addr, src_addr, len_trits] {
                    add_read(*p, &mut uses);
                }
            }
            MirStmt::SysMemMap {
                sys_buf,
                dst_addr,
                dst_status,
                len_trits,
            } => {
                add_read(*len_trits, &mut uses);
                for p in [sys_buf, dst_addr, dst_status] {
                    add_write(*p, false, &mut uses, &mut defs);
                }
            }
            MirStmt::SysMemUnmap {
                sys_buf,
                addr,
                len_trits,
            } => {
                add_read(*addr, &mut uses);
                add_read(*len_trits, &mut uses);
                add_write(*sys_buf, false, &mut uses, &mut defs);
            }
            MirStmt::ConstString { dst, .. } | MirStmt::VtableAddr { dst, .. } => {
                add_write(*dst, false, &mut uses, &mut defs)
            }
            MirStmt::DynamicIndexAddr {
                dst_ptr,
                data_addr,
                index,
                ..
            } => {
                add_read(*data_addr, &mut uses);
                add_read(*index, &mut uses);
                add_write(*dst_ptr, false, &mut uses, &mut defs);
            }
            MirStmt::IndexAddr {
                dst_ptr,
                base,
                index,
                ..
            } => {
                add_read(*base, &mut uses);
                add_read(*index, &mut uses);
                add_write(*dst_ptr, false, &mut uses, &mut defs);
            }
            MirStmt::ConstInt { dst, .. }
            | MirStmt::ConstTrit { dst, .. }
            | MirStmt::ConstBool { dst, .. }
            | MirStmt::ConstFloat { dst, .. }
            | MirStmt::VecFillConstInt { dst, .. }
            | MirStmt::VecFillConstTrit { dst, .. }
            | MirStmt::VecFillConstBool { dst, .. } => add_write(*dst, false, &mut uses, &mut defs),
            MirStmt::ZeroRange { dst, .. } => add_write(*dst, true, &mut uses, &mut defs),
            MirStmt::Copy { dst, src }
            | MirStmt::WidenInt { dst, src }
            | MirStmt::NarrowInt { dst, src }
            | MirStmt::IntToFloat { dst, src }
            | MirStmt::FloatToInt { dst, src }
            | MirStmt::FloatCvt { dst, src }
            | MirStmt::BoolToTrit { dst, src }
            | MirStmt::Unary { dst, src, .. }
            | MirStmt::VecRepeatCopy { dst, elem: src, .. }
            | MirStmt::VecUnary { dst, src, .. }
            | MirStmt::VecSum { dst, src, .. } => {
                add_read(*src, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::ListSum {
                dst,
                data_addr,
                len,
                ..
            } => {
                add_read(*data_addr, &mut uses);
                add_read(*len, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::Cmp3 { dst, lhs, rhs }
            | MirStmt::Binary { dst, lhs, rhs, .. }
            | MirStmt::VecBinary { dst, lhs, rhs, .. }
            | MirStmt::VecDot { dst, lhs, rhs, .. } => {
                add_read(*lhs, &mut uses);
                add_read(*rhs, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::VecTDot {
                dst,
                int_vec,
                trit_vec,
                ..
            } => {
                add_read(*int_vec, &mut uses);
                add_read(*trit_vec, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::VecSelect3 {
                dst,
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                add_read(*mask, &mut uses);
                add_read(*neg, &mut uses);
                add_read(*zero, &mut uses);
                add_read(*pos, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::IfaceCall {
                dst,
                receiver,
                args,
                ..
            } => {
                add_read(*receiver, &mut uses);
                for a in args {
                    match a {
                        CallArg::ByValue(p) | CallArg::ByAddr(p) => add_read(*p, &mut uses),
                    }
                }
                if let Some(d) = dst {
                    add_write(*d, false, &mut uses, &mut defs);
                }
            }
            MirStmt::Call { dst, args, .. } => {
                for a in args {
                    match a {
                        CallArg::ByValue(p) | CallArg::ByAddr(p) => add_read(*p, &mut uses),
                    }
                }
                if let Some(d) = dst {
                    add_write(*d, false, &mut uses, &mut defs);
                }
            }
        }
        (uses, defs)
    };

    let collect_term_uses = |term: &MirTerm| -> Vec<usize> {
        let mut uses = Vec::new();
        let mut add = |p: Place| match p.root {
            PlaceRoot::Local(lid) | PlaceRoot::IndirectLocal(lid) if reusable[lid.0] => {
                uses.push(lid.0);
            }
            _ => {}
        };
        match term {
            MirTerm::BranchBool { cond, .. } => add(*cond),
            MirTerm::BranchTrit { scrutinee, .. } => add(*scrutinee),
            MirTerm::Goto(_) | MirTerm::Return => {}
        }
        uses
    };

    let n_blocks = func.blocks.len();
    let mut live_in: Vec<HashSet<usize>> = vec![HashSet::new(); n_blocks];
    let mut live_out: Vec<HashSet<usize>> = vec![HashSet::new(); n_blocks];

    loop {
        let mut changed = false;
        for b in (0..n_blocks).rev() {
            let mut out_set = HashSet::new();
            match &func.blocks[b].term {
                MirTerm::Goto(s) => out_set.extend(&live_in[s.0]),
                MirTerm::BranchBool {
                    true_bb, false_bb, ..
                } => {
                    out_set.extend(&live_in[true_bb.0]);
                    out_set.extend(&live_in[false_bb.0]);
                }
                MirTerm::BranchTrit {
                    neg_bb,
                    zero_bb,
                    pos_bb,
                    ..
                } => {
                    out_set.extend(&live_in[neg_bb.0]);
                    out_set.extend(&live_in[zero_bb.0]);
                    out_set.extend(&live_in[pos_bb.0]);
                }
                MirTerm::Return => {}
            }

            let mut cur = out_set.clone();
            for u in collect_term_uses(&func.blocks[b].term) {
                cur.insert(u);
            }
            for stmt in func.blocks[b].stmts.iter().rev() {
                let (uses, defs) = collect_stmt_io(stmt);
                for d in defs {
                    cur.remove(&d);
                }
                for u in uses {
                    cur.insert(u);
                }
            }

            if cur != live_in[b] || out_set != live_out[b] {
                live_in[b] = cur;
                live_out[b] = out_set;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut interfere: Vec<HashSet<usize>> = vec![HashSet::new(); n_locals];
    let add_pair = |interfere: &mut [HashSet<usize>], a: usize, b: usize| {
        if a != b {
            interfere[a].insert(b);
            interfere[b].insert(a);
        }
    };
    let add_clique = |interfere: &mut [HashSet<usize>], set: &HashSet<usize>| {
        let items: Vec<usize> = set.iter().copied().collect();
        for i in 0..items.len() {
            for j in (i + 1)..items.len() {
                add_pair(interfere, items[i], items[j]);
            }
        }
    };

    for b in 0..n_blocks {
        let mut live = live_out[b].clone();
        add_clique(&mut interfere, &live);
        for u in collect_term_uses(&func.blocks[b].term) {
            live.insert(u);
        }
        add_clique(&mut interfere, &live);

        for stmt in func.blocks[b].stmts.iter().rev() {
            let (uses, defs) = collect_stmt_io(stmt);
            for i in 0..defs.len() {
                let d = defs[i];
                for &x in &live {
                    add_pair(&mut interfere, d, x);
                }
                for &u in &uses {
                    add_pair(&mut interfere, d, u);
                }
                for &d2 in &defs[(i + 1)..] {
                    add_pair(&mut interfere, d, d2);
                }
            }
            for d in defs {
                live.remove(&d);
            }
            for u in uses {
                live.insert(u);
            }
            add_clique(&mut interfere, &live);
        }
    }

    // Place wider temp slots first, breaking ties by LocalId for determinism.
    packable_ids.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1 .0.cmp(&b.1 .0)));
    let mut placed: Vec<(usize, i64, i64)> = Vec::with_capacity(packable_ids.len());
    let mut max_temp_end = 0i64;

    for (w, lid) in packable_ids {
        let mut forbidden: Vec<(i64, i64)> = placed
            .iter()
            .filter(|(other_id, _, _)| interfere[lid.0].contains(other_id))
            .map(|&(_, s, e)| (s, e))
            .collect();
        forbidden.sort_unstable();

        let mut start = 0i64;
        for (fs, fe) in forbidden {
            if start + w <= fs {
                break;
            }
            if start < fe {
                start = fe;
            }
        }
        let end = start + w;
        placed.push((lid.0, start, end));
        func.locals[lid.0].fp_neg_offset = fixed_locals_trits + end;
        max_temp_end = max_temp_end.max(end);
    }

    func.locals_trits = fixed_locals_trits + max_temp_end;
}
