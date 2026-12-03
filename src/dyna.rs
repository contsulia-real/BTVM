//! `.dyna` runtime dynamic shared library image format for BTVM Phase 2B.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use crate::core::{H, M, Trit, validate_trit};
use crate::memory::Permissions;
use crate::pkg_meta::{
    ContentHash, DynaImport, DynaNeed, PackageMeta, sha256, validate_import_tables,
};

mod codec;
#[cfg(test)]
mod tests;

pub const DYNA_MAGIC: [Trit; 9] = [-1, 1, 0, 1, -1, 1, 0, -1, 1];
pub const DYNA_VERSION: i64 = 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaSegment {
    pub rel_addr: i64,
    pub memory_size: i64,
    pub perms: Permissions,
    pub data: Vec<Trit>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaExport {
    pub name: String,
    pub seg_idx: u32,
    pub offset: i64,
    pub abi_fingerprint: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DynaRelocKind {
    Abs27,
    Abs9,
}

impl DynaRelocKind {
    pub const fn width_trits(self) -> i64 {
        match self {
            Self::Abs27 => 27,
            Self::Abs9 => 9,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaReloc {
    pub seg_idx: u32,
    pub offset: i64,
    pub kind: DynaRelocKind,
    pub target_rel_addr: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DynaHook {
    pub seg_idx: u32,
    pub offset: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DynaStubKind {
    InterfaceHeader,
    GenericTemplate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaStub {
    pub module_path: Vec<String>,
    pub kind: DynaStubKind,
    pub content: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaImage {
    pub meta: PackageMeta,
    pub segments: Vec<DynaSegment>,
    pub exports: Vec<DynaExport>,
    pub relocs: Vec<DynaReloc>,
    pub stubs: Vec<DynaStub>,
    pub dyna_needs: Vec<DynaNeed>,
    pub dyna_imports: Vec<DynaImport>,
    pub init: Option<DynaHook>,
    pub fini: Option<DynaHook>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DynaError {
    InvalidPackedByte {
        offset: usize,
        byte: u8,
    },
    UnexpectedEof {
        required_trits: u128,
        remaining_trits: u128,
    },
    TrailingBytes {
        count: usize,
    },
    NonzeroPadding {
        trit_offset: u128,
    },
    InvalidMagic,
    UnsupportedVersion(i64),
    InvalidCount(String),
    InvalidFormat(String),
    InvalidPermissionTrit(Trit),
    InvalidDataTrit(Trit),
    WritableExecutableSegment(usize),
    OverlappingSegments(usize, usize),
    ImageTooLarge(i128),
}

impl fmt::Display for DynaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPackedByte { offset, byte } => {
                write!(
                    f,
                    "invalid packed byte 0x{byte:02x} at byte offset {offset}"
                )
            }
            Self::UnexpectedEof {
                required_trits,
                remaining_trits,
            } => write!(
                f,
                "unexpected end of .dyna stream: needed {required_trits} trits, found {remaining_trits}"
            ),
            Self::TrailingBytes { count } => write!(f, "trailing {count} byte(s) in .dyna"),
            Self::NonzeroPadding { trit_offset } => {
                write!(f, "nonzero trailing padding trit at offset {trit_offset}")
            }
            Self::InvalidMagic => write!(f, "invalid .dyna magic header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported .dyna version {v}"),
            Self::InvalidCount(msg) | Self::InvalidFormat(msg) => f.write_str(msg),
            Self::InvalidPermissionTrit(t) => write!(f, "invalid permission trit {t}"),
            Self::InvalidDataTrit(t) => write!(f, "invalid segment data trit {t}"),
            Self::WritableExecutableSegment(idx) => {
                write!(f, "segment {idx} violates W^X (both write and exec set)")
            }
            Self::OverlappingSegments(a, b) => {
                write!(f, "segments {a} and {b} overlap in relative address space")
            }
            Self::ImageTooLarge(span) => {
                write!(f, ".dyna total address span {span} exceeds 27T space")
            }
        }
    }
}

impl std::error::Error for DynaError {}

impl DynaImage {
    pub fn compute_content_hash(&self) -> Result<ContentHash, DynaError> {
        let mut clone = self.clone();
        clone.meta.content_hash = ContentHash::ZERO;
        let bytes = clone.to_bytes()?;
        Ok(sha256(&bytes))
    }

    pub fn finalize_hash(&mut self) -> Result<ContentHash, DynaError> {
        let hash = self.compute_content_hash()?;
        self.meta.content_hash = hash;
        Ok(hash)
    }

    /// Validates layout, metadata, W^X invariant, exports, relocations, imports, and hooks.
    pub fn validate(&self) -> Result<i64, DynaError> {
        self.meta.validate().map_err(DynaError::InvalidFormat)?;
        if self.segments.is_empty() {
            return Err(DynaError::InvalidFormat(".dyna has no segments".into()));
        }
        let mut ranges: BTreeMap<i64, (i64, usize)> = BTreeMap::new();
        let mut max_end: i128 = 0;
        let mut seg_info = Vec::with_capacity(self.segments.len());

        for (idx, seg) in self.segments.iter().enumerate() {
            if seg.perms.write && seg.perms.exec {
                return Err(DynaError::WritableExecutableSegment(idx));
            }
            if seg.rel_addr < 0 || seg.rel_addr > H {
                return Err(DynaError::InvalidFormat(format!(
                    "segment {idx} rel_addr {} out of range",
                    seg.rel_addr
                )));
            }
            if !(1..=M).contains(&seg.memory_size) {
                return Err(DynaError::InvalidFormat(format!(
                    "segment {idx} memory_size {} out of range",
                    seg.memory_size
                )));
            }
            if i128::from(seg.data.len() as u64) > i128::from(seg.memory_size) {
                return Err(DynaError::InvalidFormat(format!(
                    "segment {idx} data length {} exceeds memory_size {}",
                    seg.data.len(),
                    seg.memory_size
                )));
            }
            for &trit in &seg.data {
                if validate_trit(trit).is_err() {
                    return Err(DynaError::InvalidDataTrit(trit));
                }
            }
            let end = i128::from(seg.rel_addr) + i128::from(seg.memory_size);
            if end > i128::from(H) {
                return Err(DynaError::ImageTooLarge(end));
            }
            let end_i64 = end as i64;
            if let Some((_, &(prev_end, other))) = ranges.range(..seg.rel_addr).next_back()
                && prev_end > seg.rel_addr
            {
                return Err(DynaError::OverlappingSegments(idx, other));
            }
            if let Some((&next_start, &(_, other))) = ranges.range(seg.rel_addr..).next()
                && next_start < end_i64
            {
                return Err(DynaError::OverlappingSegments(idx, other));
            }
            ranges.insert(seg.rel_addr, (end_i64, idx));
            max_end = max_end.max(end);
            seg_info.push((
                seg.perms.read && seg.perms.write && !seg.perms.exec,
                seg.memory_size,
            ));
        }

        if max_end < 1 || max_end > i128::from(H) {
            return Err(DynaError::ImageTooLarge(max_end));
        }

        let mut seen_names = HashSet::with_capacity(self.exports.len());
        for exp in &self.exports {
            if exp.name.is_empty() {
                return Err(DynaError::InvalidFormat("empty .dyna export name".into()));
            }
            if !seen_names.insert(&exp.name) {
                return Err(DynaError::InvalidFormat(format!(
                    "duplicate .dyna export '{}'",
                    exp.name
                )));
            }
            let seg = self.segments.get(exp.seg_idx as usize).ok_or_else(|| {
                DynaError::InvalidFormat(format!(
                    "export '{}' references out-of-range segment {}",
                    exp.name, exp.seg_idx
                ))
            })?;
            if exp.offset < 0 || exp.offset >= seg.memory_size {
                return Err(DynaError::InvalidFormat(format!(
                    "export '{}' offset {} out of bounds for segment {}",
                    exp.name, exp.offset, exp.seg_idx
                )));
            }
        }

        for rel in &self.relocs {
            let seg = self.segments.get(rel.seg_idx as usize).ok_or_else(|| {
                DynaError::InvalidFormat(format!(
                    "reloc references out-of-range segment {}",
                    rel.seg_idx
                ))
            })?;
            let width = rel.kind.width_trits();
            if rel.offset < 0
                || i128::from(rel.offset) + i128::from(width) > i128::from(seg.data.len() as u64)
            {
                return Err(DynaError::InvalidFormat(format!(
                    "reloc offset {} width {} outside initialized data of segment {}",
                    rel.offset, width, rel.seg_idx
                )));
            }
            if rel.target_rel_addr < 0 || i128::from(rel.target_rel_addr) >= max_end {
                return Err(DynaError::InvalidFormat(format!(
                    "reloc target_rel_addr {} outside image span 0..{max_end}",
                    rel.target_rel_addr
                )));
            }
        }

        for (label, hook_opt) in [("init", self.init), ("fini", self.fini)] {
            if let Some(hook) = hook_opt {
                let seg = self.segments.get(hook.seg_idx as usize).ok_or_else(|| {
                    DynaError::InvalidFormat(format!(
                        "{label} hook references out-of-range segment {}",
                        hook.seg_idx
                    ))
                })?;
                if !seg.perms.exec {
                    return Err(DynaError::InvalidFormat(format!(
                        "{label} hook segment {} is not executable",
                        hook.seg_idx
                    )));
                }
                if hook.offset < 0 || hook.offset >= seg.memory_size {
                    return Err(DynaError::InvalidFormat(format!(
                        "{label} hook offset {} outside segment {}",
                        hook.offset, hook.seg_idx
                    )));
                }
            }
        }

        for stub in &self.stubs {
            if stub.module_path.is_empty() || stub.module_path.iter().any(String::is_empty) {
                return Err(DynaError::InvalidFormat(
                    "empty module_path in .dyna interface stub".into(),
                ));
            }
        }
        validate_import_tables(
            &self.dyna_needs,
            &self.dyna_imports,
            self.segments.len(),
            &seg_info,
        )
        .map_err(DynaError::InvalidFormat)?;

        Ok(max_end as i64)
    }
}
