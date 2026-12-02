//! Submodule extracted from check.rs.

use super::*;

type ResolvedTopFuncSig = (Vec<(ParamMode, String, Type)>, Type, SubstEnv);

impl<'ast> Checker<'ast> {
    pub(super) fn new() -> Self {
        Self {
            iface_decls: Vec::new(),
            generic_ifaces: Vec::new(),
            iface_mono_cache: HashMap::new(),
            types: TypeRegistry::new(),
            impls: ImplTable::default(),
            global_borrows: Rc::default(),
            global_view_checks: GlobalViewChecks::default(),
            func_clears_var_params: HashMap::new(),
            globals: Vec::new(),
            funcs: Vec::new(),
            methods: HashMap::new(),
            static_methods: HashMap::new(),
            method_targets: HashMap::new(),
            concrete_struct_decls: HashMap::new(),
            concrete_generic_methods: HashMap::new(),
            generic_structs: Vec::new(),
            generic_enums: Vec::new(),
            generic_funcs: Vec::new(),
            generic_exts: Vec::new(),
            struct_mono_cache: HashMap::new(),
            enum_mono_cache: HashMap::new(),
            func_mono_cache: HashMap::new(),
            mono_worklist: VecDeque::new(),
            instantiating_types: 0,
            pending_layout_structs: Vec::new(),
            pending_layout_enums: Vec::new(),
            pending_layout_lists: Vec::new(),
            pending_layout_vecs: Vec::new(),
            layout_state: HashMap::new(),
            module_sources: Vec::new(),
        }
    }

    pub(super) fn attach_mod_err(&self, mid: ModuleId, err: CompileError) -> CompileError {
        if let Some((file, src)) = self.module_sources.get(mid.0) {
            if !src.is_empty() {
                return err.with_source(file.clone(), src.clone());
            }
        }
        err
    }

    pub(super) fn finalize_pending_layouts(&mut self) -> Result<(), CompileError> {
        pub(super) fn visit_type(
            ty: Type,
            span: Span,
            types: &mut TypeRegistry,
            state: &mut HashMap<(bool, usize), VisitState>,
        ) -> Result<u32, CompileError> {
            match ty {
                Type::Struct(cs) => visit((false, cs.0), span, types, state),
                Type::Enum(ce) => visit((true, ce.0), span, types, state),
                Type::Ptr(_) => Ok(27),
                Type::Vec(vid) => {
                    let elem = types.vecs[vid.0].elem;
                    let len = types.vecs[vid.0].len;
                    if i64::from(len) > btvm::core::H {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "vector length {len} exceeds BTVM H bound ({})",
                                btvm::core::H
                            ),
                        ));
                    }
                    let elem_w = visit_type(elem, span, types, state)?;
                    if len > 0 && elem_w == 0 {
                        return Err(CompileError::new(
                            span,
                            format!(
                                "non-empty `vec<{}, {len}>` cannot have zero-width element type",
                                types.type_name(elem)
                            ),
                        ));
                    }
                    let total = elem_w.checked_mul(len).ok_or_else(|| {
                        CompileError::new(span, "vector layout width exceeds u32 capacity")
                    })?;
                    types.vecs[vid.0].elem_width_trits = elem_w;
                    types.vecs[vid.0].width_trits = total;
                    Ok(total)
                }
                scalar => Ok(scalar.width_trits()),
            }
        }

        pub(super) fn visit(
            key: (bool, usize),
            span: Span,
            types: &mut TypeRegistry,
            state: &mut HashMap<(bool, usize), VisitState>,
        ) -> Result<u32, CompileError> {
            match state.get(&key) {
                Some(VisitState::Done) => {
                    let ty = if key.0 {
                        Type::Enum(EnumId(key.1))
                    } else {
                        Type::Struct(StructId(key.1))
                    };
                    return Ok(types.width_trits(ty));
                }
                Some(VisitState::Visiting) => {
                    return Err(CompileError::new(
                        span,
                        "recursive composite type has infinite size",
                    ));
                }
                None => {}
            }
            state.insert(key, VisitState::Visiting);

            if !key.0 {
                let sid = key.1;
                let num_fields = types.structs[sid].fields.len();
                let mut offset = 0u32;
                for fidx in 0..num_fields {
                    let fty = types.structs[sid].fields[fidx].ty;
                    let fw = visit_type(fty, span, types, state)?;
                    let fdef = &mut types.structs[sid].fields[fidx];
                    fdef.offset_trits = offset;
                    fdef.width_trits = fw;
                    offset = offset.checked_add(fw).ok_or_else(|| {
                        CompileError::new(span, "struct layout width exceeds u32 capacity")
                    })?;
                }
                types.structs[sid].width_trits = offset;
                state.insert(key, VisitState::Done);
                Ok(offset)
            } else {
                let eid = key.1;
                let payload_base = types.enums[eid].payload_offset_trits;
                let num_vars = types.enums[eid].variants.len();
                let mut max_payload = 0u32;
                for vidx in 0..num_vars {
                    let num_fields = types.enums[eid].variants[vidx].fields.len();
                    let mut v_off = 0u32;
                    for fidx in 0..num_fields {
                        let fty = types.enums[eid].variants[vidx].fields[fidx].ty;
                        let fw = visit_type(fty, span, types, state)?;
                        let fdef = &mut types.enums[eid].variants[vidx].fields[fidx];
                        fdef.offset_trits = payload_base + v_off;
                        fdef.width_trits = fw;
                        v_off = v_off.checked_add(fw).ok_or_else(|| {
                            CompileError::new(
                                span,
                                "enum variant layout width exceeds u32 capacity",
                            )
                        })?;
                    }
                    types.enums[eid].variants[vidx].payload_width_trits = v_off;
                    max_payload = max_payload.max(v_off);
                }
                let total = payload_base.checked_add(max_payload).ok_or_else(|| {
                    CompileError::new(span, "enum layout width exceeds u32 capacity")
                })?;
                types.enums[eid].max_payload_width_trits = max_payload;
                types.enums[eid].width_trits = total;
                state.insert(key, VisitState::Done);
                Ok(total)
            }
        }

        while !self.pending_layout_structs.is_empty()
            || !self.pending_layout_enums.is_empty()
            || !self.pending_layout_vecs.is_empty()
            || !self.pending_layout_lists.is_empty()
        {
            let structs_todo = std::mem::take(&mut self.pending_layout_structs);
            let enums_todo = std::mem::take(&mut self.pending_layout_enums);
            let vecs_todo = std::mem::take(&mut self.pending_layout_vecs);
            let lists_todo = std::mem::take(&mut self.pending_layout_lists);

            for (sid, sp) in structs_todo {
                visit((false, sid.0), sp, &mut self.types, &mut self.layout_state)?;
            }
            for (eid, sp) in enums_todo {
                visit((true, eid.0), sp, &mut self.types, &mut self.layout_state)?;
            }
            for idx in 0..self.types.enums.len() {
                if self.types.result_types(EnumId(idx)).is_some()
                    && !self.layout_state.contains_key(&(true, idx))
                {
                    visit(
                        (true, idx),
                        Span::default(),
                        &mut self.types,
                        &mut self.layout_state,
                    )?;
                }
            }
            for (vid, sp) in vecs_todo {
                visit_type(Type::Vec(vid), sp, &mut self.types, &mut self.layout_state)?;
            }
            for (lid, sp) in lists_todo {
                let elem = self.types.lists[lid.0].elem;
                let width = visit_type(elem, sp, &mut self.types, &mut self.layout_state)?;
                if width == 0 {
                    return Err(CompileError::new(
                        sp,
                        "list element type cannot have zero width",
                    ));
                }
                self.types.lists[lid.0].elem_width_trits = width;
            }
        }
        // An interface signature can intern its variadic slice before the
        // element's struct, enum or vector layout has been populated.
        for i in 0..self.types.slices.len() {
            let elem = self.types.slices[i].elem;
            self.types.slices[i].elem_width_trits = self.types.width_trits(elem);
        }
        Ok(())
    }

    pub(super) fn instantiate_struct(
        &mut self,
        gsid: GenericStructId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        finalize_widths: bool,
        span: Span,
    ) -> Result<StructId, CompileError> {
        if let Some(&sid) = self.struct_mono_cache.get(&(gsid, args.clone())) {
            return Ok(sid);
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic type)",
            ));
        }
        let (def_mod, decl) = self.generic_structs[gsid.0];
        let child_subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let mono_name = format_mono_name(&decl.name, &args, &self.types);
        let sid = StructId(self.types.structs.len());
        self.types.structs.push(StructDef {
            id: sid,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            name: mono_name,
            fields: Vec::new(),
            width_trits: 0,
            drop_fn: None,
        });
        self.types.set_struct_origin(sid, gsid.0, args.clone());
        self.struct_mono_cache.insert((gsid, args), sid);
        self.instantiating_types += 1;

        let inner_res: Result<(), CompileError> = (|| {
            let mut fdefs = Vec::with_capacity(decl.fields.len());
            for f in &decl.fields {
                let fty = resolve_type(
                    &f.ty,
                    def_mod,
                    all_scopes,
                    self,
                    &child_subst,
                    false,
                    depth + 1,
                )?;
                if fty == Type::Unit {
                    return Err(CompileError::new(
                        f.span,
                        "struct fields cannot have type `unit`",
                    ));
                }
                fdefs.push(FieldDef {
                    is_pub: f.is_pub,
                    name: f.name.clone(),
                    ty: fty,
                    is_var: f.mutability == Mutability::Var,
                    offset_trits: 0,
                    width_trits: 0,
                });
            }
            self.types.structs[sid.0].fields = fdefs;
            self.pending_layout_structs.push((sid, decl.span));

            if let Some(m) = decl.methods.iter().find(|m| m.name == "drop") {
                let sig = self.register_method_sig(
                    def_mod,
                    all_scopes,
                    Type::Struct(sid),
                    &sanitize_symbol(&self.types.structs[sid.0].name.clone()),
                    m,
                    "__m",
                    &child_subst,
                    depth + 1,
                )?;
                if m.self_param != Some(SelfParam::Var)
                    || !m.params.is_empty()
                    || sig.return_type != Type::Unit
                {
                    return Err(CompileError::new(
                        m.span,
                        "destructor `drop` must have exact signature `func drop(var self) -> unit`",
                    ));
                }
                self.types.structs[sid.0].drop_fn = Some(sig.id.0);
                self.methods
                    .insert((Type::Struct(sid), "drop".to_string()), sig.clone());
                self.mono_worklist.push_back(PendingMonoBody {
                    mod_id: def_mod,
                    id: sig.id,
                    sig,
                    decl: m,
                    subst: child_subst,
                    mono_depth: depth + 1,
                });
            }
            Ok(())
        })();

        self.instantiating_types -= 1;
        inner_res.map_err(|e| self.attach_mod_err(def_mod, e))?;
        if finalize_widths && self.instantiating_types == 0 {
            self.finalize_pending_layouts()
                .map_err(|e| self.attach_mod_err(def_mod, e))?;
        }
        if !decl.implements.is_empty() {
            self.impls.pending_types.push((Type::Struct(sid), span));
        }
        Ok(sid)
    }

    pub(super) fn instantiate_enum(
        &mut self,
        geid: GenericEnumId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        finalize_widths: bool,
        span: Span,
    ) -> Result<EnumId, CompileError> {
        if let Some(&eid) = self.enum_mono_cache.get(&(geid, args.clone())) {
            return Ok(eid);
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic type)",
            ));
        }
        let (def_mod, decl) = self.generic_enums[geid.0];
        let child_subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let mono_name = format_mono_name(&decl.name, &args, &self.types);
        let (tag_ty, tag_base) =
            TypeRegistry::enum_tag_spec(decl.variants.len()).expect("validated generic enum");
        let tag_w = tag_ty.width_trits();
        let mut vdefs = Vec::with_capacity(decl.variants.len());
        for (vidx, vdecl) in decl.variants.iter().enumerate() {
            vdefs.push(EnumVariantDef {
                name: vdecl.name.clone(),
                tag_value: tag_base + vidx as i64,
                fields: Vec::new(),
                payload_width_trits: 0,
            });
        }
        let eid = EnumId(self.types.enums.len());
        self.types.enums.push(EnumDef {
            id: eid,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            name: mono_name,
            tag_ty,
            payload_offset_trits: tag_w,
            max_payload_width_trits: 0,
            width_trits: tag_w,
            variants: vdefs,
        });
        self.types.set_enum_origin(eid, geid.0, args.clone());
        self.enum_mono_cache.insert((geid, args), eid);
        self.instantiating_types += 1;

        let inner_res: Result<(), CompileError> = (|| {
            for (vidx, vdecl) in decl.variants.iter().enumerate() {
                let mut vfdefs = Vec::with_capacity(vdecl.fields.len());
                for f in &vdecl.fields {
                    let fty = resolve_type(
                        &f.ty,
                        def_mod,
                        all_scopes,
                        self,
                        &child_subst,
                        false,
                        depth + 1,
                    )?;
                    if fty == Type::Unit {
                        return Err(CompileError::new(
                            f.span,
                            "enum payload fields cannot have type `unit`",
                        ));
                    }
                    vfdefs.push(FieldDef {
                        is_pub: true,
                        name: f.name.clone(),
                        ty: fty,
                        is_var: f.mutability == Mutability::Var,
                        offset_trits: 0,
                        width_trits: 0,
                    });
                }
                self.types.enums[eid.0].variants[vidx].fields = vfdefs;
            }
            self.pending_layout_enums.push((eid, decl.span));
            Ok(())
        })();

        self.instantiating_types -= 1;
        inner_res.map_err(|e| self.attach_mod_err(def_mod, e))?;
        if finalize_widths && self.instantiating_types == 0 {
            self.finalize_pending_layouts()
                .map_err(|e| self.attach_mod_err(def_mod, e))?;
        }
        if !decl.implements.is_empty() {
            self.impls.pending_types.push((Type::Enum(eid), span));
        }
        Ok(eid)
    }

    #[inline(never)]
    fn resolve_generic_top_func_sig(
        &mut self,
        def_mod: ModuleId,
        decl: &'ast FuncDecl,
        args: &[MonoArg],
        all_scopes: &[ModScope],
        depth: usize,
    ) -> Result<ResolvedTopFuncSig, CompileError> {
        let subst = build_subst_from_mono(&decl.generics, args, def_mod, all_scopes, self)?;
        let mut params = Vec::with_capacity(decl.params.len());
        for p in &decl.params {
            let ty = resolve_type(&p.ty, def_mod, all_scopes, self, &subst, true, depth + 1)?;
            params.push((p.mode, p.name.clone(), param_type(&mut self.types, p, ty)));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            def_mod,
            all_scopes,
            self,
            &subst,
            true,
            depth + 1,
        )?;
        Ok((params, ret_ty, subst))
    }

    pub(super) fn instantiate_top_func(
        &mut self,
        gfid: GenericFuncId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::TopFunc(gfid, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic function)",
            ));
        }
        let (def_mod, decl) = self.generic_funcs[gfid.0];
        let (params, ret_ty, subst) = self
            .resolve_generic_top_func_sig(def_mod, decl, &args, all_scopes, depth)
            .map_err(|e| self.attach_mod_err(def_mod, e))?;
        let id = FuncId(self.funcs.len());
        let symbol = format!(
            "m{}__{}__mono_{}",
            def_mod.0,
            sanitize_symbol(&decl.name),
            id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: def_mod.0,
            is_pub: decl.is_pub,
            symbol,
            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id,
            sig: sig.clone(),
            decl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn instantiate_struct_method(
        &mut self,
        gsid: GenericStructId,
        method_idx: usize,
        struct_args: &[MonoArg],
        method_args: Vec<MonoArg>,
        recv_sid: StructId,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let mut combined_args = struct_args.to_vec();
        combined_args.extend(method_args);
        let key = FuncMonoKey::StructMethod(gsid, method_idx, combined_args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic method)",
            ));
        }
        let (def_mod, st_decl) = self.generic_structs[gsid.0];
        let mdecl = &st_decl.methods[method_idx];
        let mut all_params = st_decl.generics.clone();
        all_params.extend(mdecl.generics.clone());
        let subst = build_subst_from_mono(&all_params, &combined_args, def_mod, all_scopes, self)?;
        let recv_ty = Type::Struct(recv_sid);
        let recv_disp = sanitize_symbol(&self.types.structs[recv_sid.0].name.clone());
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            mdecl,
            "__m",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        if mdecl.generics.is_empty() {
            if mdecl.self_param.is_some() {
                self.methods
                    .insert((recv_ty, mdecl.name.clone()), sig.clone());
            } else {
                self.static_methods
                    .insert((recv_ty, mdecl.name.clone()), sig.clone());
            }
        }
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl: mdecl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    pub(super) fn instantiate_concrete_struct_method(
        &mut self,
        recv_sid: StructId,
        method_idx: usize,
        method_args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::ConcreteStructMethod(recv_sid, method_idx, method_args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive generic method)",
            ));
        }
        let (def_mod, st_decl) = self.concrete_struct_decls[&recv_sid];
        let mdecl = &st_decl.methods[method_idx];
        let subst =
            build_subst_from_mono(&mdecl.generics, &method_args, def_mod, all_scopes, self)?;
        let recv_ty = Type::Struct(recv_sid);
        let recv_disp = sanitize_symbol(&self.types.structs[recv_sid.0].name.clone());
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            mdecl,
            "__m",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl: mdecl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    pub(super) fn instantiate_ext_method(
        &mut self,
        geid: GenericExtId,
        args: Vec<MonoArg>,
        all_scopes: &[ModScope],
        depth: usize,
        span: Span,
    ) -> Result<FuncSig, CompileError> {
        let key = FuncMonoKey::ExtMethod(geid, args.clone());
        if let Some(sig) = self.func_mono_cache.get(&key) {
            return Ok(sig.clone());
        }
        if depth >= MAX_MONO_DEPTH {
            return Err(CompileError::new(
                span,
                "generic instantiation depth limit exceeded (possible infinite recursive extension method)",
            ));
        }
        let (def_mod, decl) = self.generic_exts[geid.0];
        let subst = build_subst_from_mono(&decl.generics, &args, def_mod, all_scopes, self)?;
        let recv_ty = resolve_type(
            decl.receiver.as_ref().expect("extension receiver"),
            def_mod,
            all_scopes,
            self,
            &subst,
            true,
            depth + 1,
        )?;
        let recv_disp = sanitize_symbol(&self.types.type_name(recv_ty));
        let sig = self.register_method_sig(
            def_mod,
            all_scopes,
            recv_ty,
            &recv_disp,
            decl,
            "__ext",
            &subst,
            depth + 1,
        )?;
        self.func_mono_cache.insert(key, sig.clone());
        self.mono_worklist.push_back(PendingMonoBody {
            mod_id: def_mod,
            id: sig.id,
            sig: sig.clone(),
            decl,
            subst,
            mono_depth: depth + 1,
        });
        Ok(sig)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn register_method_sig(
        &mut self,
        cur_mod: ModuleId,
        all_scopes: &[ModScope],
        recv_ty: Type,
        recv_name: &str,
        decl: &FuncDecl,
        prefix: &str,
        subst: &SubstEnv,
        depth: usize,
    ) -> Result<FuncSig, CompileError> {
        let mut method_env = subst.clone();
        method_env.types.insert("Self".into(), recv_ty);
        let subst = &method_env;
        let mut params =
            Vec::with_capacity(decl.params.len() + usize::from(decl.self_param.is_some()));
        if let Some(sp) = decl.self_param {
            let smode = match sp {
                SelfParam::Val => ParamMode::Val,
                SelfParam::Var => ParamMode::Var,
                SelfParam::Move => ParamMode::Move,
            };
            params.push((smode, "self".to_string(), recv_ty));
        }
        for p in &decl.params {
            if p.name == "self" {
                return Err(CompileError::new(
                    p.span,
                    "method receiver `self` must be the first parameter",
                ));
            }
            let ty = resolve_type(&p.ty, cur_mod, all_scopes, self, subst, true, depth)?;
            params.push((p.mode, p.name.clone(), param_type(&mut self.types, p, ty)));
        }
        let ret_ty = resolve_type(
            &decl.return_type,
            cur_mod,
            all_scopes,
            self,
            subst,
            true,
            depth,
        )?;
        let id = FuncId(self.funcs.len());
        let symbol = format!(
            "m{}_{prefix}_{recv_name}__{}__{}",
            cur_mod.0, decl.name, id.0
        );
        let sig = FuncSig {
            id,
            owner_mod: cur_mod.0,
            is_pub: decl.is_pub,
            symbol,
            is_variadic: decl.params.last().is_some_and(|p| p.is_variadic),
            params,
            return_type: ret_ty,
        };
        self.funcs.push(None);
        self.method_targets.insert(id, recv_ty);
        Ok(sig)
    }

    pub(super) fn check_global_init(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        expr: &Expr,
        target: Type,
    ) -> Result<TypedExpr, CompileError> {
        let mut fn_ctx = FnChecker {
            init: InitState::with_globals(self.global_borrows.clone()),
            checker: self,
            scope,
            all_scopes,
            local_scopes: vec![HashMap::new()],
            func_scopes: vec![HashMap::new()],
            block_owned_stack: vec![Vec::new()],
            locals: Vec::new(),
            return_type: Type::Unit,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: true,
            in_unsafe: false,
            active_borrows: Vec::new(),
            expr_borrows: Box::default(),
            symbol_prefix: "__global".to_string(),
            subst: SubstEnv::empty(),
            mono_depth: 0,
            local_func_cache: HashMap::new(),
            var_decl_spans: HashMap::new(),
            move_spans: HashMap::new(),
        };
        let checked = fn_ctx
            .check_expr_ctx(expr, Some(target), true)
            .map_err(|e| fn_ctx.checker.attach_mod_err(ModuleId(scope.mod_id), e))?;
        let origins = fn_ctx.expr_origins(&checked);
        fn_ctx
            .validate_escape(&origins, 0, expr.span)
            .map_err(|e| fn_ctx.checker.attach_mod_err(ModuleId(scope.mod_id), e))?;
        if !origins.is_empty() {
            let id = VarId(fn_ctx.checker.globals.len());
            Rc::make_mut(&mut fn_ctx.checker.global_borrows)
                .var_borrows
                .insert((id, true).into(), origins);
        }
        debug_assert!(fn_ctx.locals.is_empty());
        fn_ctx
            .coerce_to(checked, target, expr.span)
            .map_err(|e| fn_ctx.checker.attach_mod_err(ModuleId(scope.mod_id), e))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_func_body(
        &mut self,
        scope: &ModScope,
        all_scopes: &[ModScope],
        id: FuncId,
        sig: &FuncSig,
        decl: &FuncDecl,
        outer_funcs: &[HashMap<String, FuncSig>],
        subst: SubstEnv,
        mono_depth: usize,
    ) -> Result<(), CompileError> {
        let mut subst = subst;
        if let Some(&ty) = self.method_targets.get(&id) {
            subst.types.insert("Self".into(), ty);
        }

        let mut func_scopes = outer_funcs.to_vec();
        func_scopes.push(HashMap::new());
        let mut fn_ctx = FnChecker {
            init: InitState::with_globals(self.global_borrows.clone()),
            checker: self,
            scope,
            all_scopes,
            local_scopes: vec![HashMap::new()],
            func_scopes,
            block_owned_stack: Vec::new(),
            locals: Vec::new(),
            return_type: sig.return_type,
            loop_stack: Vec::new(),
            reachable: true,
            in_global_init: false,
            in_unsafe: false,
            active_borrows: Vec::new(),
            expr_borrows: Box::default(),
            symbol_prefix: sig.symbol.clone(),
            subst,
            mono_depth,
            local_func_cache: HashMap::new(),
            var_decl_spans: HashMap::new(),
            move_spans: HashMap::new(),
        };

        let mut param_ids = Vec::with_capacity(sig.params.len());
        let mod_id = ModuleId(scope.mod_id);
        for (pmode, pname, pty) in &sig.params {
            if *pty == Type::Unit {
                return Err(self.attach_mod_err(
                    mod_id,
                    CompileError::new(decl.span, "parameters cannot have type `unit`"),
                ));
            }
            if fn_ctx.local_scopes[0].contains_key(pname) {
                return Err(self.attach_mod_err(
                    mod_id,
                    CompileError::new(decl.span, format!("duplicate parameter '{pname}'")),
                ));
            }
            let pid = VarId(fn_ctx.locals.len());
            let is_var = *pmode == ParamMode::Var;
            let is_move_param = *pmode == ParamMode::Move;
            fn_ctx.locals.push(TypedVar {
                id: pid,
                name: pname.clone(),
                ty: *pty,
                is_var,
                is_param: true,
                is_move_param,
                is_borrowed_ptr: false,
            });
            fn_ctx.var_decl_spans.insert(pid, decl.span);
            fn_ctx.local_scopes[0].insert(
                pname.clone(),
                VarEntry {
                    id: pid,
                    ty: *pty,
                    is_var,
                    is_global: false,
                    is_move_param,
                    decl_span: decl.span,
                },
            );
            fn_ctx.register_param_borrows(pid, *pty);
            fn_ctx.init.mark_init(pid);
            param_ids.push(pid);
        }

        let typed_body = fn_ctx
            .check_block(&decl.body)
            .map_err(|e| fn_ctx.checker.attach_mod_err(mod_id, e))?;
        let always_returns = !fn_ctx.reachable;
        if sig.return_type != Type::Unit && !always_returns {
            return Err(self.attach_mod_err(
                mod_id,
                CompileError::new(
                    decl.span,
                    format!(
                        "function '{}' must explicitly `return` on all control-flow paths",
                        decl.name
                    ),
                ),
            ));
        }

        fn_ctx.finish_var_param_clears(id);
        fn_ctx.finish_global_returns(id);
        let locals = std::mem::take(&mut fn_ctx.locals);
        self.funcs[id.0] = Some(TypedFunc {
            id,
            symbol: sig.symbol.clone(),
            params: param_ids,
            return_type: sig.return_type,
            locals,
            body: typed_body,
            span: decl.span,
            source_file: self
                .module_sources
                .get(scope.mod_id)
                .map(|(p, _)| p.clone()),
        });
        Ok(())
    }
}
