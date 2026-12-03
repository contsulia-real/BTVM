//! Submodule extracted from parent module.

use super::*;

pub(super) fn lower_list_drop_glue(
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
        last_source_line: 0,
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
        extern_link: None,
        source_file: None,
        source_line: 0,
    };
    pack_temp_slots(&mut mir_fn, types, &ctx.temp_locals, &ctx.addr_taken_temps);
    mir_fn
}

#[derive(Clone)]
pub(super) struct CleanupEntry {
    place: Place,
    ty: Type,
    flag: Place,
    partial_group: Option<usize>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum CleanupFrameKind {
    Lexical,
    Temp,
}

pub(super) struct CleanupFrame {
    kind: CleanupFrameKind,
    entries: Vec<CleanupEntry>,
}

impl<'a> LowerCtx<'a> {
    pub(super) fn alloc_zeroed_drop_flag(&mut self, prefix: &str) -> Place {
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

    pub(super) fn prepend_entry_flag_inits(&mut self) {
        if !self.entry_flag_inits.is_empty() {
            self.entry_flag_inits.append(&mut self.blocks[0].stmts);
            self.blocks[0].stmts = std::mem::take(&mut self.entry_flag_inits);
        }
    }

    pub(super) fn var_cleanup_entry(&self, vid: VarId) -> Option<CleanupEntry> {
        let flag = *self.drop_flags.get(&vid)?;
        let ty = self.local_tys[&vid];
        Some(CleanupEntry {
            place: self.var_place(vid, false, ty),
            ty,
            flag,
            partial_group: None,
        })
    }

    pub(super) fn push_lexical_scope(&mut self, vars: &[VarId]) {
        let entries = vars
            .iter()
            .filter_map(|&vid| self.var_cleanup_entry(vid))
            .collect();
        self.cleanup_stack.push(CleanupFrame {
            kind: CleanupFrameKind::Lexical,
            entries,
        });
    }

    pub(super) fn push_temp_scope(&mut self) {
        self.cleanup_stack.push(CleanupFrame {
            kind: CleanupFrameKind::Temp,
            entries: Vec::new(),
        });
    }

    pub(super) fn pin_cond_before_temp_drop(&mut self, c: Place) -> Place {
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

    pub(super) fn pop_and_drop_cleanup_frame(&mut self) {
        let frame = self.cleanup_stack.pop().expect("active cleanup frame");
        if !self.terminated {
            for entry in frame.entries.into_iter().rev() {
                self.emit_drop_entry_if_live(&entry);
            }
        }
    }

    pub(super) fn temp_entries(&mut self) -> &mut Vec<CleanupEntry> {
        &mut self
            .cleanup_stack
            .iter_mut()
            .rev()
            .find(|frame| frame.kind == CleanupFrameKind::Temp)
            .expect("active full expression")
            .entries
    }

    pub(super) fn arm_temp_entry(&mut self, place: Place, ty: Type, partial_group: Option<usize>) {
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

    pub(super) fn register_temp_drop(&mut self, place: Place, ty: Type) {
        self.arm_temp_entry(place, ty, None);
    }

    pub(super) fn begin_partial_group(&mut self) -> usize {
        self.partial_group_counter += 1;
        self.partial_group_counter
    }

    pub(super) fn arm_partial_drop(&mut self, group_id: usize, place: Place, ty: Type) {
        self.arm_temp_entry(place, ty, Some(group_id));
    }

    pub(super) fn disarm_partial_group(&mut self, group_id: usize, emit_clear: bool) {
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

    pub(super) fn emit_drop_entry_if_live(&mut self, entry: &CleanupEntry) {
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

    pub(super) fn emit_drop_var_if_live(&mut self, vid: VarId) {
        if let Some(entry) = self.var_cleanup_entry(vid) {
            self.emit_drop_entry_if_live(&entry);
        }
    }

    pub(super) fn unwind_cleanups_from(&mut self, from_depth: usize) {
        let entries: Vec<_> = self.cleanup_stack[from_depth..]
            .iter()
            .rev()
            .flat_map(|frame| frame.entries.iter().rev().cloned())
            .collect();
        for entry in entries {
            self.emit_drop_entry_if_live(&entry);
        }
    }

    pub(super) fn emit_drop_place(&mut self, place: Place, ty: Type) {
        if !self.types.needs_drop(ty) {
            return;
        }
        match ty {
            Type::String => self.drop_string(place),
            Type::List(lid) => {
                if let Some(&glue_id) = self.list_drop_glue.get(&lid) {
                    if let PlaceRoot::Local(loc) = place.root
                        && self.temp_locals.contains(&loc)
                    {
                        self.addr_taken_temps.insert(loc);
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
                if let PlaceRoot::Local(lid) = place.root
                    && self.temp_locals.contains(&lid)
                {
                    self.addr_taken_temps.insert(lid);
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
}
