//! Native scalar types and conversions for Tril v0.1 (P3-A1 scalar subset).

use btvm::btf::FloatFormat;
use btvm::core::{h_bound, Width};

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
        }
    }

    pub const fn width_trits(self) -> u32 {
        match self {
            Self::Trit | Self::Bool => 1,
            Self::I3 => 3,
            Self::I9 => 9,
            Self::I27 | Self::F27 => 27,
            Self::F54 => 54,
            Self::Unit => 0,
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
            // Note: `i27` (or narrow int) paired with `f27` has no lossless common target
            // because `i27 -> f27` is lossy and `f27 -> i27` is invalid without `to`.
            //Wait: `(trit|i3|i9|i27)` vs `f27`: both can losslessly widen to `f54`, or is mixed `(int, f27)` disallowed?
            // Spec §4.2 widening chain gives `int -> i27 -> f54` and `f27 -> f54`, so common join is `f54` if desired?
            // Wait: explicit §4.2 says `i27 -> f27` is disallowed implicitly; both `i27 -> f54` and `f27 -> f54` are lossless!
            // Let's check: joining `i27` and `f27` via `f54` is lossless for both operands!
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
