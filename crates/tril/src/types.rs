//! Types, composite layout registry, and lossless conversions for Tril v0.1 (§3.1, §4.2).

use std::collections::HashMap;

use btvm::btf::FloatFormat;
use btvm::core::{h_bound, Width, H};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct StructId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct EnumId(pub usize);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct VecId(pub usize);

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
    pub name: String,
    pub ty: Type,
    pub is_var: bool,
    pub offset_trits: u32,
    pub width_trits: u32,
}

#[derive(Clone, Debug)]
pub struct StructDef {
    pub id: StructId,
    pub name: String,
    pub fields: Vec<FieldDef>,
    pub width_trits: u32,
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
    pub name: String,
    pub tag_ty: Type,
    pub payload_offset_trits: u32,
    pub max_payload_width_trits: u32,
    pub width_trits: u32,
    pub variants: Vec<EnumVariantDef>,
}

#[derive(Clone, Debug, Default)]
pub struct TypeRegistry {
    pub structs: Vec<StructDef>,
    pub enums: Vec<EnumDef>,
    pub vecs: Vec<VecDef>,
    vec_intern: HashMap<(Type, u32), VecId>,
}

impl TypeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn vec_def(&self, id: VecId) -> &VecDef {
        &self.vecs[id.0]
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

    pub fn width_trits(&self, ty: Type) -> u32 {
        match ty {
            Type::Struct(id) => self.structs[id.0].width_trits,
            Type::Enum(id) => self.enums[id.0].width_trits,
            Type::Vec(id) => self.vecs[id.0].width_trits,
            _ => ty.width_trits(),
        }
    }

    pub fn type_name(&self, ty: Type) -> String {
        match ty {
            Type::Struct(id) => self.structs[id.0].name.clone(),
            Type::Enum(id) => self.enums[id.0].name.clone(),
            Type::Vec(id) => {
                let v = &self.vecs[id.0];
                format!("vec<{}, {}>", self.type_name(v.elem), v.len)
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
            Self::Unit => "unit",
            Self::Struct(_) => "<struct>",
            Self::Enum(_) => "<enum>",
            Self::Vec(_) => "<vec>",
        }
    }

    pub const fn is_composite(self) -> bool {
        matches!(self, Self::Struct(_) | Self::Enum(_) | Self::Vec(_))
    }

    /// Fixed scalar width in Trits (`0` for `Unit`; composites require `TypeRegistry::width_trits`).
    pub const fn width_trits(self) -> u32 {
        match self {
            Self::Trit | Self::Bool => 1,
            Self::I3 => 3,
            Self::I9 => 9,
            Self::I27 | Self::F27 => 27,
            Self::F54 => 54,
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
