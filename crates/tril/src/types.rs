//! Types, composite layout registry, and lossless conversions for Tril v0.1 (§3.1, §4.2).

use std::collections::HashMap;

use btvm::btf::FloatFormat;
use btvm::core::{H, Width, h_bound};

mod ext;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ListId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SliceId(pub usize);

#[derive(Clone, Debug)]
pub struct SliceDef {
    pub id: SliceId,
    pub elem: Type,
    pub elem_width_trits: u32,
}

impl SliceDef {
    pub fn readonly_elem(&self) -> Type {
        match self.elem {
            Type::IfaceView(iface, _) => Type::IfaceView(iface, false),
            Type::Func(fid, _) => Type::Func(fid, false),
            elem => elem,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ListDef {
    pub id: ListId,
    pub elem: Type,
    pub elem_width_trits: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct StructId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct EnumId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct VecId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PtrId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IfaceId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct VtableId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FuncTypeId(pub usize);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct FuncTypeDef {
    pub id: FuncTypeId,
    pub params: Vec<(crate::ast::ParamMode, Type)>,
    pub return_type: Type,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Type {
    Trit,
    Bool,
    I3,
    I9,
    I27,
    F27,
    F54,
    Unit,
    Struct(StructId),
    Enum(EnumId),
    Vec(VecId),
    Ptr(PtrId),
    IfaceView(IfaceId, bool),
    Func(FuncTypeId, bool),
    String,
    List(ListId),
    Slice(SliceId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PtrDef {
    pub id: PtrId,
    pub elem: Type,
    pub is_var: bool,
    pub nullable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VecDef {
    pub id: VecId,
    pub elem: Type,
    pub len: u32,
    pub elem_width_trits: u32,
    pub width_trits: u32,
}

#[derive(Clone, Debug)]
pub struct FieldDef {
    pub is_pub: bool,
    pub name: String,
    pub ty: Type,
    pub is_var: bool,
    pub offset_trits: u32,
    pub width_trits: u32,
}

#[derive(Clone, Debug)]
pub struct StructDef {
    pub id: StructId,
    pub owner_mod: usize,
    pub is_pub: bool,
    pub is_tuple: bool,
    pub name: String,
    pub fields: Vec<FieldDef>,
    pub width_trits: u32,
    pub drop_fn: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct EnumVariantDef {
    pub name: String,
    pub tag_value: i64,
    pub fields: Vec<FieldDef>,
    pub payload_width_trits: u32,
}

#[derive(Clone, Debug)]
pub struct EnumDef {
    pub id: EnumId,
    pub owner_mod: usize,
    pub is_pub: bool,
    pub name: String,
    pub tag_ty: Type,
    pub payload_offset_trits: u32,
    pub max_payload_width_trits: u32,
    pub width_trits: u32,
    pub variants: Vec<EnumVariantDef>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MonoArg {
    Type(Type),
    Const(u32),
}

#[derive(Clone, Debug)]
pub struct IfaceMethodDef {
    pub is_variadic: bool,
    pub name: String,
    pub self_mode: Option<crate::ast::SelfParam>,
    pub params: Vec<(crate::ast::ParamMode, Type)>,
    pub return_type: Type,
}

#[derive(Clone, Debug)]
pub struct IfaceDef {
    pub id: IfaceId,
    pub owner_mod: usize,
    pub is_pub: bool,
    pub name: String,
    pub methods: Vec<IfaceMethodDef>,
    pub object_safe: bool,
}

#[derive(Clone, Debug)]
pub struct VtableDef {
    pub id: VtableId,
    pub concrete_ty: Type,
    pub iface_id: IfaceId,
    pub methods: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct TypeRegistry {
    pub error_struct: StructId,
    pub range_struct: StructId,
    pub range_incl_struct: StructId,
    pub lists: Vec<ListDef>,
    pub slices: Vec<SliceDef>,
    slice_intern: HashMap<Type, SliceId>,
    list_intern: HashMap<Type, ListId>,
    result_intern: HashMap<(Type, Type), EnumId>,
    result_meta: HashMap<EnumId, (Type, Type)>,
    struct_origin: HashMap<StructId, (usize, Vec<MonoArg>)>,
    enum_origin: HashMap<EnumId, (usize, Vec<MonoArg>)>,
    iface_origin: HashMap<IfaceId, (usize, Vec<MonoArg>)>,
    pub structs: Vec<StructDef>,
    pub enums: Vec<EnumDef>,
    pub vecs: Vec<VecDef>,
    pub ptrs: Vec<PtrDef>,
    pub ifaces: Vec<IfaceDef>,
    pub vtables: Vec<VtableDef>,
    pub func_types: Vec<FuncTypeDef>,
    tuple_intern: HashMap<Vec<Type>, StructId>,
    func_type_intern: HashMap<(Vec<(crate::ast::ParamMode, Type)>, Type), FuncTypeId>,
    vec_intern: HashMap<(Type, u32), VecId>,
    ptr_intern: HashMap<(Type, bool, bool), PtrId>,
    vtable_intern: HashMap<(Type, IfaceId), VtableId>,
}

impl Default for TypeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeRegistry {
    pub fn new() -> Self {
        Self {
            error_struct: StructId(0),
            range_struct: StructId(1),
            range_incl_struct: StructId(2),
            structs: ext::builtin_structs(),
            lists: vec![],
            slices: vec![],
            slice_intern: HashMap::new(),
            enums: vec![],
            vecs: vec![],
            ptrs: vec![],
            ifaces: vec![],
            vtables: vec![],
            func_types: vec![],
            tuple_intern: HashMap::new(),
            func_type_intern: HashMap::new(),
            list_intern: HashMap::new(),
            vec_intern: HashMap::new(),
            ptr_intern: HashMap::new(),
            vtable_intern: HashMap::new(),
            result_intern: HashMap::new(),
            result_meta: HashMap::new(),
            struct_origin: HashMap::new(),
            enum_origin: HashMap::new(),
            iface_origin: HashMap::new(),
        }
    }

    pub fn set_iface_origin(&mut self, id: IfaceId, template_id: usize, args: Vec<MonoArg>) {
        self.iface_origin.insert(id, (template_id, args));
    }

    pub fn iface_origin(&self, id: IfaceId) -> Option<(usize, &[MonoArg])> {
        self.iface_origin
            .get(&id)
            .map(|(tid, args)| (*tid, args.as_slice()))
    }

    pub fn intern_vtable(
        &mut self,
        concrete_ty: Type,
        iface_id: IfaceId,
        methods: Vec<usize>,
    ) -> VtableId {
        if let Some(&id) = self.vtable_intern.get(&(concrete_ty, iface_id)) {
            return id;
        }
        let id = VtableId(self.vtables.len());
        self.vtables.push(VtableDef {
            id,
            concrete_ty,
            iface_id,
            methods,
        });
        self.vtable_intern.insert((concrete_ty, iface_id), id);
        id
    }

    pub fn contains_iface_view(&self, ty: Type) -> bool {
        fn visit(reg: &TypeRegistry, ty: Type, seen: &mut std::collections::HashSet<Type>) -> bool {
            if !seen.insert(ty) {
                return false;
            }
            match ty {
                Type::IfaceView(..) | Type::Func(..) => true,
                Type::Struct(sid) => reg.structs[sid.0]
                    .fields
                    .iter()
                    .any(|f| visit(reg, f.ty, seen)),
                Type::Enum(eid) => reg.enums[eid.0]
                    .variants
                    .iter()
                    .any(|v| v.fields.iter().any(|f| visit(reg, f.ty, seen))),
                Type::Vec(vid) => visit(reg, reg.vecs[vid.0].elem, seen),
                Type::List(lid) => visit(reg, reg.lists[lid.0].elem, seen),
                Type::Slice(sid) => visit(reg, reg.slice_def(sid).elem, seen),
                _ => false,
            }
        }
        visit(self, ty, &mut std::collections::HashSet::new())
    }

    pub fn contains_var_iface_view(&self, ty: Type) -> bool {
        fn visit(reg: &TypeRegistry, ty: Type, seen: &mut std::collections::HashSet<Type>) -> bool {
            if !seen.insert(ty) {
                return false;
            }
            match ty {
                Type::IfaceView(_, true) | Type::Func(_, true) => true,
                Type::Struct(sid) => reg.structs[sid.0]
                    .fields
                    .iter()
                    .any(|f| visit(reg, f.ty, seen)),
                Type::Enum(eid) => reg.enums[eid.0]
                    .variants
                    .iter()
                    .any(|v| v.fields.iter().any(|f| visit(reg, f.ty, seen))),
                Type::Vec(vid) => {
                    let v = &reg.vecs[vid.0];
                    v.len > 0 && visit(reg, v.elem, seen)
                }
                Type::List(lid) => visit(reg, reg.lists[lid.0].elem, seen),
                _ => false,
            }
        }
        visit(self, ty, &mut std::collections::HashSet::new())
    }

    pub fn set_struct_origin(&mut self, id: StructId, template_id: usize, args: Vec<MonoArg>) {
        self.struct_origin.insert(id, (template_id, args));
    }

    pub fn struct_origin(&self, id: StructId) -> Option<(usize, &[MonoArg])> {
        self.struct_origin
            .get(&id)
            .map(|(tid, args)| (*tid, args.as_slice()))
    }

    pub fn set_enum_origin(&mut self, id: EnumId, template_id: usize, args: Vec<MonoArg>) {
        self.enum_origin.insert(id, (template_id, args));
    }

    pub fn enum_origin(&self, id: EnumId) -> Option<(usize, &[MonoArg])> {
        self.enum_origin
            .get(&id)
            .map(|(tid, args)| (*tid, args.as_slice()))
    }

    pub fn intern_slice(&mut self, elem: Type) -> SliceId {
        if let Some(&id) = self.slice_intern.get(&elem) {
            return id;
        }
        let id = SliceId(self.slices.len());
        self.slices.push(SliceDef {
            id,
            elem,
            elem_width_trits: self.width_trits(elem),
        });
        self.slice_intern.insert(elem, id);
        id
    }

    pub fn slice_def(&self, id: SliceId) -> &SliceDef {
        &self.slices[id.0]
    }

    pub fn intern_list(&mut self, elem: Type) -> ListId {
        if let Some(id) = self.list_intern.get(&elem) {
            return *id;
        }
        let id = ListId(self.lists.len());
        self.lists.push(ListDef {
            id,
            elem,
            elem_width_trits: self.width_trits(elem),
        });
        self.list_intern.insert(elem, id);
        id
    }
    pub fn intern_list_checked(&mut self, elem: Type) -> Result<ListId, String> {
        if matches!(elem, Type::Slice(_)) {
            return Err("a borrowed variadic slice cannot be a collection element".into());
        }
        if self.width_trits(elem) == 0 {
            return Err("list element type cannot have zero width".into());
        }
        Ok(self.intern_list(elem))
    }
    pub fn result_types(&self, id: EnumId) -> Option<(Type, Type)> {
        self.result_meta.get(&id).copied()
    }
    pub fn intern_result(&mut self, ok: Type, err: Type) -> EnumId {
        if let Some(id) = self.result_intern.get(&(ok, err)) {
            return *id;
        }
        let id = EnumId(self.enums.len());
        let variants = [("Ok", "value", -1, ok), ("Err", "error", 0, err)]
            .into_iter()
            .map(|(name, field, tag_value, ty)| {
                let width = self.width_trits(ty);
                EnumVariantDef {
                    name: name.into(),
                    tag_value,
                    payload_width_trits: width,
                    fields: if ty == Type::Unit {
                        vec![]
                    } else {
                        vec![FieldDef {
                            is_pub: true,
                            name: field.into(),
                            ty,
                            is_var: false,
                            offset_trits: 1,
                            width_trits: width,
                        }]
                    },
                }
            })
            .collect();
        let width = self.width_trits(ok).max(self.width_trits(err));
        self.enums.push(EnumDef {
            id,
            owner_mod: usize::MAX,
            is_pub: true,
            name: format!("Result<{}, {}>", self.type_name(ok), self.type_name(err)),
            tag_ty: Type::Trit,
            payload_offset_trits: 1,
            max_payload_width_trits: width,
            width_trits: width.saturating_add(1),
            variants,
        });
        self.result_intern.insert((ok, err), id);
        self.result_meta.insert(id, (ok, err));
        id
    }

    pub fn vec_def(&self, id: VecId) -> &VecDef {
        &self.vecs[id.0]
    }

    pub fn find_vec(&self, elem: Type, len: u32) -> Option<VecId> {
        self.vec_intern.get(&(elem, len)).copied()
    }

    /// Interns `(elem, len)` before composite field widths are finalized (Pass 0b).
    pub fn intern_vec(&mut self, elem: Type, len: u32) -> VecId {
        if let Some(&id) = self.vec_intern.get(&(elem, len)) {
            return id;
        }
        let id = VecId(self.vecs.len());
        self.vecs.push(VecDef {
            id,
            elem,
            len,
            elem_width_trits: 0,
            width_trits: 0,
        });
        self.vec_intern.insert((elem, len), id);
        id
    }

    /// Interns `(elem, len)` with full §3.1 zero-width and BTVM count validation.
    pub fn intern_vec_checked(&mut self, elem: Type, len: u32) -> Result<VecId, String> {
        if matches!(elem, Type::Slice(_)) {
            return Err("a borrowed variadic slice cannot be a collection element".into());
        }
        if i64::from(len) > H {
            return Err(format!("vector length {len} exceeds BTVM H bound ({H})"));
        }
        let elem_w = self.width_trits(elem);
        if len > 0 && elem_w == 0 {
            return Err(format!(
                "non-empty `vec<{}, {len}>` cannot have zero-width element type",
                self.type_name(elem)
            ));
        }
        let total = elem_w.checked_mul(len).ok_or_else(|| {
            format!(
                "vector `vec<{}, {len}>` width exceeds u32 capacity",
                self.type_name(elem)
            )
        })?;
        let id = self.intern_vec(elem, len);
        self.vecs[id.0].elem_width_trits = elem_w;
        self.vecs[id.0].width_trits = total;
        Ok(id)
    }

    pub fn ptr_def(&self, id: PtrId) -> &PtrDef {
        &self.ptrs[id.0]
    }

    pub fn intern_ptr(&mut self, elem: Type, is_var: bool, nullable: bool) -> PtrId {
        if let Some(&id) = self.ptr_intern.get(&(elem, is_var, nullable)) {
            return id;
        }
        let id = PtrId(self.ptrs.len());
        self.ptrs.push(PtrDef {
            id,
            elem,
            is_var,
            nullable,
        });
        self.ptr_intern.insert((elem, is_var, nullable), id);
        id
    }

    pub fn is_move(&self, ty: Type) -> bool {
        match ty {
            Type::String | Type::List(_) => true,
            Type::Struct(sid) => {
                let st = &self.structs[sid.0];
                st.drop_fn.is_some() || st.fields.iter().any(|f| self.is_move(f.ty))
            }
            Type::Enum(eid) => self.enums[eid.0]
                .variants
                .iter()
                .any(|v| v.fields.iter().any(|f| self.is_move(f.ty))),
            Type::Vec(vid) => {
                let v = &self.vecs[vid.0];
                v.len > 0 && self.is_move(v.elem)
            }
            _ => false,
        }
    }

    pub fn needs_drop(&self, ty: Type) -> bool {
        self.is_move(ty)
    }

    pub fn can_implicit_widen(&self, from: Type, to: Type) -> bool {
        if from == to {
            return true;
        }
        if let (Type::Ptr(a), Type::Ptr(b)) = (from, to) {
            let pa = &self.ptrs[a.0];
            let pb = &self.ptrs[b.0];
            return pa.elem == pb.elem
                && (!pa.nullable || pb.nullable)
                && (pa.is_var || !pb.is_var);
        }
        if let (Type::IfaceView(ia, va), Type::IfaceView(ib, vb)) = (from, to) {
            return ia == ib && (va || !vb);
        }
        if let (Type::Func(fa, va), Type::Func(fb, vb)) = (from, to) {
            return fa == fb && (!va || vb);
        }
        from.can_implicit_widen(to)
    }

    pub fn unify_branch(&self, a: Type, b: Type) -> Option<Type> {
        if a == b {
            return Some(a);
        }
        if let (Type::IfaceView(ia, va), Type::IfaceView(ib, vb)) = (a, b) {
            return (ia == ib).then_some(Type::IfaceView(ia, va && vb));
        }
        if let (Type::Func(fa, va), Type::Func(fb, vb)) = (a, b) {
            return (fa == fb).then_some(Type::Func(fa, va || vb));
        }
        if let (Type::Ptr(pa_id), Type::Ptr(pb_id)) = (a, b) {
            let pa = &self.ptrs[pa_id.0];
            let pb = &self.ptrs[pb_id.0];
            if pa.elem == pb.elem {
                if self.can_implicit_widen(a, b) {
                    return Some(b);
                }
                if self.can_implicit_widen(b, a) {
                    return Some(a);
                }
                // `var ptr<T>` + `ptr<T>?` => `ptr<T>?`
                let is_var = pa.is_var && pb.is_var;
                let nullable = pa.nullable || pb.nullable;
                if let Some(&pid) = self.ptr_intern.get(&(pa.elem, is_var, nullable)) {
                    return Some(Type::Ptr(pid));
                }
            }
            return None;
        }
        a.unify_branch(b)
    }

    pub fn width_trits(&self, ty: Type) -> u32 {
        match ty {
            Type::Struct(id) => self.structs[id.0].width_trits,
            Type::Enum(id) => self.enums[id.0].width_trits,
            Type::Vec(id) => self.vecs[id.0].width_trits,
            Type::Ptr(_) => 27,
            Type::IfaceView(..) | Type::Func(..) => 54,
            _ => ty.width_trits(),
        }
    }

    pub fn type_name(&self, ty: Type) -> String {
        match ty {
            Type::List(id) => format!("list<{}>", self.type_name(self.lists[id.0].elem)),
            Type::Slice(id) => format!("...{}", self.type_name(self.slice_def(id).elem)),
            Type::Struct(id) => self.structs[id.0].name.clone(),
            Type::Enum(id) => self.enums[id.0].name.clone(),
            Type::IfaceView(id, is_var) => {
                if is_var {
                    format!("var {}", self.ifaces[id.0].name)
                } else {
                    self.ifaces[id.0].name.clone()
                }
            }
            Type::Func(id, is_var) => self.format_func_type_name(id, is_var),
            Type::Vec(id) => {
                let v = &self.vecs[id.0];
                format!("vec<{}, {}>", self.type_name(v.elem), v.len)
            }
            Type::Ptr(id) => {
                let p = &self.ptrs[id.0];
                let mut s = if p.is_var {
                    format!("var ptr<{}>", self.type_name(p.elem))
                } else {
                    format!("ptr<{}>", self.type_name(p.elem))
                };
                if p.nullable {
                    s.push('?');
                }
                s
            }
            _ => ty.name().to_string(),
        }
    }

    pub fn is_unit_only_enum(&self, eid: EnumId) -> bool {
        self.enums[eid.0]
            .variants
            .iter()
            .all(|v| v.fields.is_empty())
    }

    /// Selects the smallest balanced integer tag type covering `variant_count` variants (§3.1).
    pub fn enum_tag_spec(variant_count: usize) -> Option<(Type, i64)> {
        if variant_count == 0 {
            return None;
        }
        if variant_count <= 3 {
            Some((Type::Trit, -1))
        } else if variant_count <= 27 {
            Some((Type::I3, -13))
        } else if variant_count <= 19_683 {
            Some((Type::I9, -9_841))
        } else {
            Some((Type::I27, 0))
        }
    }
}

impl Type {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "trit" | "i1" => Some(Self::Trit),
            "bool" => Some(Self::Bool),
            "i3" => Some(Self::I3),
            "i9" => Some(Self::I9),
            "i27" => Some(Self::I27),
            "f27" => Some(Self::F27),
            "f54" => Some(Self::F54),
            "string" => Some(Self::String),
            "unit" => Some(Self::Unit),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Trit => "trit",
            Self::Bool => "bool",
            Self::I3 => "i3",
            Self::I9 => "i9",
            Self::I27 => "i27",
            Self::F27 => "f27",
            Self::F54 => "f54",
            Self::String => "string",
            Self::List(_) => "<list>",
            Self::Slice(_) => "<slice>",
            Self::Unit => "unit",
            Self::Struct(_) => "<struct>",
            Self::Enum(_) => "<enum>",
            Self::Vec(_) => "<vec>",
            Self::Ptr(_) => "<ptr>",
            Self::IfaceView(..) => "<interface>",
            Self::Func(..) => "<func>",
        }
    }

    pub const fn is_composite(self) -> bool {
        matches!(
            self,
            Self::String | Self::List(_) | Self::Struct(_) | Self::Enum(_) | Self::Vec(_)
        )
    }

    /// Fixed scalar width in Trits (`0` for `Unit`; composites require `TypeRegistry::width_trits`).
    pub const fn width_trits(self) -> u32 {
        match self {
            Self::Trit | Self::Bool => 1,
            Self::I3 => 3,
            Self::I9 => 9,
            Self::I27 | Self::F27 | Self::Ptr(_) => 27,
            Self::F54 | Self::IfaceView(..) | Self::Func(..) | Self::Slice(_) => 54,
            Self::String | Self::List(_) => 81,
            Self::Unit => 0,
            Self::Struct(_) | Self::Enum(_) | Self::Vec(_) => 0,
        }
    }

    pub const fn int_width(self) -> Option<Width> {
        match self {
            Self::Trit => Some(Width::W1),
            Self::I3 => Some(Width::W3),
            Self::I9 => Some(Width::W9),
            Self::I27 => Some(Width::W27),
            _ => None,
        }
    }

    pub const fn float_format(self) -> Option<FloatFormat> {
        match self {
            Self::F27 => Some(FloatFormat::Float27),
            Self::F54 => Some(FloatFormat::Float54),
            _ => None,
        }
    }

    pub const fn is_int(self) -> bool {
        self.int_width().is_some()
    }

    pub const fn is_float(self) -> bool {
        self.float_format().is_some()
    }

    pub const fn is_numeric(self) -> bool {
        self.is_int() || self.is_float()
    }

    pub fn int_bounds(self) -> Option<(i128, i128)> {
        let w = self.int_width()?.trits();
        let h = h_bound(w);
        Some((-h, h))
    }

    /// Lossless implicit widening chain from §4.2:
    /// `trit(i1) -> i3 -> i9 -> i27 -> f54`, and `f27 -> f54`.
    pub fn can_implicit_widen(self, to: Self) -> bool {
        if self == to {
            return true;
        }
        matches!(
            (self, to),
            (Self::Trit, Self::I3 | Self::I9 | Self::I27 | Self::F54)
                | (Self::I3, Self::I9 | Self::I27 | Self::F54)
                | (Self::I9, Self::I27 | Self::F54)
                | (Self::I27, Self::F54)
                | (Self::F27, Self::F54)
        )
    }

    /// Unified numeric type for binary operand promotion when `self` and `other`
    /// follow the §4.2 lossless widening lattice.
    pub fn unify_numeric(self, other: Self) -> Option<Self> {
        if self == other && self.is_numeric() {
            return Some(self);
        }
        if self.is_numeric() && other.is_numeric() {
            if self.can_implicit_widen(other) {
                return Some(other);
            }
            if other.can_implicit_widen(self) {
                return Some(self);
            }
            if (self.is_int() && other == Self::F27) || (other.is_int() && self == Self::F27) {
                return Some(Self::F54);
            }
        }
        None
    }

    /// Common lossless type across e.g. if/else or match branches.
    pub fn unify_branch(self, other: Self) -> Option<Self> {
        if self == other {
            return Some(self);
        }
        self.unify_numeric(other)
    }
}
