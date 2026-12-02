use super::*;

impl<'a> LowerCtx<'a> {
    pub(super) fn var_place(&self, id: VarId, is_global: bool, ty: Type) -> Place {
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

    pub(super) fn lower_typed_place(&mut self, p: &TypedPlace) -> Place {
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
                    if let PlaceRoot::Local(base_lid) = cur.root
                        && self.temp_locals.contains(&base_lid)
                    {
                        self.addr_taken_temps.insert(base_lid);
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

    pub(super) fn lower_expr_addr_place(&mut self, expr: &TypedExpr) -> Place {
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
                    if let PlaceRoot::Local(base_lid) = base_p.root
                        && self.temp_locals.contains(&base_lid)
                    {
                        self.addr_taken_temps.insert(base_lid);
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

    pub(super) fn try_expr_place(&self, expr: &TypedExpr) -> Option<Place> {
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
