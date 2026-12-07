//! Ternary Executable Format (TEF v1 / v2) images and their 5-trit byte representation.

use std::collections::BTreeMap;
use std::fmt;

use crate::core::{H, M, Trit, validate_trit};
use crate::host::MemoryHost;
use crate::memory::{Memory, MemoryRegion, Permissions};
use crate::perm::PermissionManifest;
use crate::pkg_meta::{
    ContentHash, DynaImport, DynaNeed, PackageMeta, sha256, validate_import_tables,
};
use crate::vm::Vm;

mod codec;
#[cfg(test)]
mod tests;

pub const TEF_MAGIC: [Trit; 9] = [1, 0, -1, 1, -1, 0, 0, 1, -1];
pub const TEF_VERSION: i64 = 1;
pub const TEF_VERSION_V2: i64 = 2;
pub const TEF_HEADER_TRITS: usize = 69;
pub const TEF_SEGMENT_HEADER_TRITS: usize = 90;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TefSegment {
    pub address: i64,
    pub memory_size: i64,
    pub perms: Permissions,
    pub data: Vec<Trit>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TefProgram {
    pub entry: i64,
    /// Segments in file declaration order.
    pub segments: Vec<TefSegment>,
    pub meta: Option<PackageMeta>,
    pub permissions: PermissionManifest,
    pub dyna_needs: Vec<DynaNeed>,
    pub dyna_imports: Vec<DynaImport>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TefError {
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
    InvalidSegmentCount(i128),
    InsufficientSegmentHeaders {
        count: i64,
        remaining_trits: u128,
    },
    InvalidSegmentAddress {
        segment: usize,
        address: i64,
    },
    InvalidMemorySize {
        segment: usize,
        size: i64,
    },
    SegmentEndOutOfRange {
        segment: usize,
        end: i64,
    },
    InvalidDataSize {
        segment: usize,
        size: i128,
        memory_size: i64,
    },
    InvalidPermissionTrit {
        segment: usize,
        trit: Trit,
    },
    InvalidDataTrit {
        segment: usize,
        offset: usize,
        trit: Trit,
    },
    OverlappingSegments {
        segment: usize,
        other: usize,
    },
    InvalidEntry(i64),
    UnmappedEntry(i64),
    NonExecutableEntry(i64),
    InvalidFormat(String),
    DynamicLink(String),
    AllocationFailed,
}

impl fmt::Display for TefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPackedByte { offset, byte } => {
                write!(f, "invalid packed byte {byte} at byte offset {offset}")
            }
            Self::UnexpectedEof {
                required_trits,
                remaining_trits,
            } => {
                write!(
                    f,
                    "truncated TEF: need {required_trits} trits, have {remaining_trits}"
                )
            }
            Self::TrailingBytes { count } => write!(f, "{count} trailing bytes after TEF image"),
            Self::NonzeroPadding { trit_offset } => {
                write!(f, "nonzero TEF padding at trit offset {trit_offset}")
            }
            Self::InvalidMagic => f.write_str("invalid TEF magic"),
            Self::UnsupportedVersion(version) => write!(f, "unsupported TEF version {version}"),
            Self::InvalidSegmentCount(count) => write!(f, "invalid TEF segment count {count}"),
            Self::InsufficientSegmentHeaders {
                count,
                remaining_trits,
            } => {
                write!(
                    f,
                    "{remaining_trits} trits cannot hold {count} TEF segment headers"
                )
            }
            Self::InvalidSegmentAddress { segment, address } => {
                write!(
                    f,
                    "segment {segment} starts outside the address space at {address}"
                )
            }
            Self::InvalidMemorySize { segment, size } => {
                write!(f, "segment {segment} has invalid memory size {size}")
            }
            Self::SegmentEndOutOfRange { segment, end } => {
                write!(
                    f,
                    "segment {segment} ends outside the address space at {end}"
                )
            }
            Self::InvalidDataSize {
                segment,
                size,
                memory_size,
            } => {
                write!(
                    f,
                    "segment {segment} has data size {size} outside 0..={memory_size}"
                )
            }
            Self::InvalidPermissionTrit { segment, trit } => {
                write!(f, "segment {segment} has invalid permission trit {trit}")
            }
            Self::InvalidDataTrit {
                segment,
                offset,
                trit,
            } => {
                write!(
                    f,
                    "segment {segment} has invalid data trit {trit} at offset {offset}"
                )
            }
            Self::OverlappingSegments { segment, other } => {
                write!(f, "segment {segment} overlaps segment {other}")
            }
            Self::InvalidEntry(entry) => {
                write!(f, "TEF entry {entry} is outside the address space")
            }
            Self::UnmappedEntry(entry) => write!(f, "TEF entry {entry} is unmapped"),
            Self::NonExecutableEntry(entry) => write!(f, "TEF entry {entry} is not executable"),
            Self::InvalidFormat(msg) => f.write_str(msg),
            Self::DynamicLink(msg) => write!(f, "dynamic link error: {msg}"),
            Self::AllocationFailed => f.write_str("could not allocate storage for TEF image"),
        }
    }
}

impl std::error::Error for TefError {}

type SegmentIndex = BTreeMap<i64, (i64, usize)>;

fn validate_segment_count(count: i128) -> Result<(), TefError> {
    if !(1..=i128::from(M)).contains(&count) {
        return Err(TefError::InvalidSegmentCount(count));
    }
    Ok(())
}

fn validate_segment_sizes(
    segment: usize,
    memory_size: i64,
    data_size: i128,
) -> Result<(), TefError> {
    if !(1..=M).contains(&memory_size) {
        return Err(TefError::InvalidMemorySize {
            segment,
            size: memory_size,
        });
    }
    if !(0..=i128::from(memory_size)).contains(&data_size) {
        return Err(TefError::InvalidDataSize {
            segment,
            size: data_size,
            memory_size,
        });
    }
    Ok(())
}

fn segment_end(segment: usize, address: i64, memory_size: i64) -> Result<i64, TefError> {
    if !(-H..=H).contains(&address) {
        return Err(TefError::InvalidSegmentAddress { segment, address });
    }
    let end = address + memory_size - 1;
    if end > H {
        return Err(TefError::SegmentEndOutOfRange { segment, end });
    }
    Ok(end + 1)
}

fn index_segment(
    index: &mut SegmentIndex,
    segment: usize,
    address: i64,
    end: i64,
) -> Result<(), TefError> {
    if let Some((_, &(previous_end, other))) = index.range(..address).next_back()
        && previous_end > address
    {
        return Err(TefError::OverlappingSegments { segment, other });
    }
    if let Some((&next_start, &(_, other))) = index.range(address..).next()
        && next_start < end
    {
        return Err(TefError::OverlappingSegments { segment, other });
    }
    index.insert(address, (end, segment));
    Ok(())
}

impl TefProgram {
    pub fn new(entry: i64, segments: Vec<TefSegment>) -> Self {
        Self {
            entry,
            segments,
            meta: None,
            permissions: PermissionManifest::default(),
            dyna_needs: Vec::new(),
            dyna_imports: Vec::new(),
        }
    }

    pub fn format_version(&self) -> i64 {
        if self.meta.is_none()
            && self.permissions.is_empty()
            && self.dyna_needs.is_empty()
            && self.dyna_imports.is_empty()
        {
            TEF_VERSION
        } else {
            TEF_VERSION_V2
        }
    }

    pub fn compute_content_hash(&self) -> Result<ContentHash, TefError> {
        let mut clone = self.clone();
        if let Some(meta) = &mut clone.meta {
            meta.content_hash = ContentHash::ZERO;
        } else {
            clone.meta = Some(PackageMeta::default_unnamed());
        }
        let bytes = clone.to_bytes()?;
        Ok(sha256(&bytes))
    }

    pub fn finalize_hash(&mut self) -> Result<ContentHash, TefError> {
        if self.meta.is_none() {
            self.meta = Some(PackageMeta::default_unnamed());
        }
        let hash = self.compute_content_hash()?;
        if let Some(meta) = &mut self.meta {
            meta.content_hash = hash;
        }
        Ok(hash)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, TefError> {
        codec::decode_tef(bytes)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, TefError> {
        codec::encode_tef(self)
    }

    pub fn validate(&self) -> Result<(), TefError> {
        self.validated_index().map(|_| ())
    }

    /// Builds the image's mappings and initializes sparse memory.
    pub fn to_memory(&self) -> Result<Memory, TefError> {
        let index = self.validated_index()?;
        let mut memory = Memory::new();
        for (_, segment) in index.into_values() {
            let segment = &self.segments[segment];
            let region = MemoryRegion {
                start: segment.address,
                len: segment.memory_size,
                perms: segment.perms,
            };
            memory
                .load_region(region, &segment.data)
                .expect("validated TEF region");
        }
        Ok(memory)
    }

    pub fn load_vm(&self) -> Result<Vm, TefError> {
        Vm::load_with_host(self, Box::new(MemoryHost::new()))
    }

    pub(crate) fn validated_index(&self) -> Result<SegmentIndex, TefError> {
        validate_segment_count(self.segments.len() as i128)?;
        let mut index = SegmentIndex::new();
        let mut seg_info = Vec::with_capacity(self.segments.len());
        for (segment, declaration) in self.segments.iter().enumerate() {
            validate_segment_sizes(
                segment,
                declaration.memory_size,
                declaration.data.len() as i128,
            )?;
            let end = segment_end(segment, declaration.address, declaration.memory_size)?;
            for (offset, &trit) in declaration.data.iter().enumerate() {
                validate_trit(trit).map_err(|_| TefError::InvalidDataTrit {
                    segment,
                    offset,
                    trit,
                })?;
            }
            index_segment(&mut index, segment, declaration.address, end)?;
            seg_info.push((
                declaration.perms.read && declaration.perms.write && !declaration.perms.exec,
                declaration.memory_size,
            ));
        }
        self.validate_entry(&index)?;
        if let Some(meta) = &self.meta {
            meta.validate().map_err(TefError::InvalidFormat)?;
        }
        self.permissions
            .validate()
            .map_err(TefError::InvalidFormat)?;
        if !self.permissions.is_empty() && self.meta.is_none() {
            return Err(TefError::InvalidFormat(
                "TEF with permissions requires PackageMeta".into(),
            ));
        }
        validate_import_tables(
            &self.dyna_needs,
            &self.dyna_imports,
            self.segments.len(),
            &seg_info,
        )
        .map_err(TefError::InvalidFormat)?;
        Ok(index)
    }

    fn validate_entry(&self, index: &SegmentIndex) -> Result<(), TefError> {
        let entry = self.entry;
        if !(-H..=H).contains(&entry) {
            return Err(TefError::InvalidEntry(entry));
        }
        if let Some((_, &(end, segment))) = index.range(..=entry).next_back()
            && entry < end
        {
            return if self.segments[segment].perms.exec {
                Ok(())
            } else {
                Err(TefError::NonExecutableEntry(entry))
            };
        }
        Err(TefError::UnmappedEntry(entry))
    }
}
