use super::*;

pub(super) fn builtin_structs() -> Vec<StructDef> {
    let error_def = StructDef {
        id: StructId(0),
        owner_mod: usize::MAX,
        is_pub: true,
        is_tuple: false,
        name: "Error".into(),
        fields: vec![FieldDef {
            is_pub: true,
            name: "code".into(),
            ty: Type::I27,
            is_var: false,
            offset_trits: 0,
            width_trits: 27,
        }],
        width_trits: 27,
        drop_fn: None,
    };
    let make_range = |id: StructId, name: &str| StructDef {
        id,
        owner_mod: usize::MAX,
        is_pub: true,
        is_tuple: false,
        name: name.into(),
        fields: vec![
            FieldDef {
                is_pub: true,
                name: "start".into(),
                ty: Type::I27,
                is_var: false,
                offset_trits: 0,
                width_trits: 27,
            },
            FieldDef {
                is_pub: true,
                name: "end".into(),
                ty: Type::I27,
                is_var: false,
                offset_trits: 27,
                width_trits: 27,
            },
        ],
        width_trits: 54,
        drop_fn: None,
    };
    vec![
        error_def,
        make_range(StructId(1), "Range"),
        make_range(StructId(2), "RangeInclusive"),
    ]
}

impl TypeRegistry {
    /// Interns an anonymous tuple `(T0, T1, ...)` as a canonical `StructDef` (`is_tuple = true`).
    /// Empty tuple `()` collapses to `Type::Unit`.
    pub fn intern_tuple(&mut self, elems: Vec<Type>) -> Type {
        if elems.is_empty() {
            return Type::Unit;
        }
        if let Some(&sid) = self.tuple_intern.get(&elems) {
            return Type::Struct(sid);
        }
        let sid = StructId(self.structs.len());
        let mut fields = Vec::with_capacity(elems.len());
        let mut offset = 0u32;
        let mut names = Vec::with_capacity(elems.len());
        for (idx, &ty) in elems.iter().enumerate() {
            let w = self.width_trits(ty);
            names.push(self.type_name(ty));
            fields.push(FieldDef {
                is_pub: true,
                name: idx.to_string(),
                ty,
                is_var: true,
                offset_trits: offset,
                width_trits: w,
            });
            offset = offset.saturating_add(w);
        }
        let name = if names.len() == 1 {
            format!("({},)", names[0])
        } else {
            format!("({})", names.join(", "))
        };
        self.structs.push(StructDef {
            id: sid,
            owner_mod: usize::MAX,
            is_pub: true,
            is_tuple: true,
            name,
            fields,
            width_trits: offset,
            drop_fn: None,
        });
        self.tuple_intern.insert(elems, sid);
        Type::Struct(sid)
    }

    pub fn is_tuple(&self, ty: Type) -> bool {
        matches!(ty, Type::Struct(sid) if self.structs[sid.0].is_tuple)
    }

    pub fn tuple_elems(&self, ty: Type) -> Option<Vec<Type>> {
        let Type::Struct(sid) = ty else {
            return None;
        };
        let sdef = &self.structs[sid.0];
        sdef.is_tuple
            .then(|| sdef.fields.iter().map(|f| f.ty).collect())
    }

    pub fn is_range_type(&self, ty: Type) -> Option<bool> {
        let Type::Struct(sid) = ty else {
            return None;
        };
        if sid == self.range_struct {
            Some(false)
        } else if sid == self.range_incl_struct {
            Some(true)
        } else {
            None
        }
    }

    pub fn intern_func_type(
        &mut self,
        params: Vec<(crate::ast::ParamMode, Type)>,
        return_type: Type,
    ) -> FuncTypeId {
        let key = (params.clone(), return_type);
        if let Some(&id) = self.func_type_intern.get(&key) {
            return id;
        }
        let id = FuncTypeId(self.func_types.len());
        self.func_types.push(FuncTypeDef {
            id,
            params,
            return_type,
        });
        self.func_type_intern.insert(key, id);
        id
    }

    pub fn func_type_def(&self, id: FuncTypeId) -> &FuncTypeDef {
        &self.func_types[id.0]
    }

    pub(super) fn format_func_type_name(&self, id: FuncTypeId, is_var: bool) -> String {
        let fdef = &self.func_types[id.0];
        let mut s = if is_var {
            String::from("var func(")
        } else {
            String::from("func(")
        };
        for (idx, &(mode, pty)) in fdef.params.iter().enumerate() {
            if idx > 0 {
                s.push_str(", ");
            }
            match mode {
                crate::ast::ParamMode::Val => {}
                crate::ast::ParamMode::Var => s.push_str("var "),
                crate::ast::ParamMode::Move => s.push_str("move "),
            }
            s.push_str(&self.type_name(pty));
        }
        s.push_str(") -> ");
        s.push_str(&self.type_name(fdef.return_type));
        s
    }
}
