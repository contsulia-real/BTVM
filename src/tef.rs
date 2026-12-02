//! Ternary Executable Format (TEF) images and their 5-trit byte representation.

use std::collections::BTreeMap;
use std::fmt;

use crate::core::{
    H, M, Trit, decode_balanced_i64, encode_balanced_i64, pack_5trits, unpack_5trits, validate_trit,
};
use crate::memory::{Memory, MemoryError, MemoryRegion, Permissions};
use crate::vm::Vm;

pub const TEF_MAGIC: [Trit; 9] = [1, 0, -1, 1, -1, 0, 0, 1, -1];
pub const TEF_VERSION: i64 = 1;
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
    AllocationFailed,
}

impl fmt::Display for TefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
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
            Self::AllocationFailed => f.write_str("could not allocate storage for TEF image"),
        }
    }
}

impl std::error::Error for TefError {}

// Start address -> (exclusive end, declaration index).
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

// Returns the exclusive end for a segment whose size has been validated.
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
    /// Decodes one complete, canonically packed TEF image.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, TefError> {
        let mut reader = PackedReader {
            bytes,
            position: 0,
            block: [0; 5],
        };
        reader.require(TEF_HEADER_TRITS as u128)?;
        if reader.read::<9>()? != TEF_MAGIC {
            return Err(TefError::InvalidMagic);
        }
        let version = reader.read_int::<3>()?;
        if version != TEF_VERSION {
            return Err(TefError::UnsupportedVersion(version));
        }
        let entry = reader.read_int::<27>()?;
        let count = reader.read_int::<30>()?;
        validate_segment_count(count.into())?;

        let remaining_trits = reader.remaining();
        if remaining_trits < count as u128 * TEF_SEGMENT_HEADER_TRITS as u128 {
            return Err(TefError::InsufficientSegmentHeaders {
                count,
                remaining_trits,
            });
        }

        let mut program = Self {
            entry,
            segments: Vec::new(),
        };
        let mut index = SegmentIndex::new();
        for remaining_segments in (0..count).rev() {
            let segment = program.segments.len();
            let address = reader.read_int::<27>()?;
            let memory_size = reader.read_int::<30>()?;
            let data_size = reader.read_int::<30>()?;
            validate_segment_sizes(segment, memory_size, data_size.into())?;
            let perms = Permissions::try_from(reader.read::<3>()?).map_err(|err| match err {
                MemoryError::InvalidPermissionTrit(trit) => {
                    TefError::InvalidPermissionTrit { segment, trit }
                }
                _ => unreachable!("permission conversion returned {err}"),
            })?;
            reader.require(
                data_size as u128 + remaining_segments as u128 * TEF_SEGMENT_HEADER_TRITS as u128,
            )?;

            let len = usize::try_from(data_size).map_err(|_| TefError::AllocationFailed)?;
            let mut data = Vec::new();
            data.try_reserve_exact(len)
                .map_err(|_| TefError::AllocationFailed)?;
            for _ in 0..len {
                data.push(reader.read_trit()?);
            }
            let end = segment_end(segment, address, memory_size)?;
            index_segment(&mut index, segment, address, end)?;
            program
                .segments
                .try_reserve(1)
                .map_err(|_| TefError::AllocationFailed)?;
            program.segments.push(TefSegment {
                address,
                memory_size,
                perms,
                data,
            });
        }
        reader.finish()?;
        program.validate_entry(&index)?;
        Ok(program)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, TefError> {
        self.validate()?;
        let logical_trits = self
            .segments
            .iter()
            .fold(TEF_HEADER_TRITS as u128, |total, segment| {
                total + TEF_SEGMENT_HEADER_TRITS as u128 + segment.data.len() as u128
            });
        let len =
            usize::try_from(logical_trits.div_ceil(5)).map_err(|_| TefError::AllocationFailed)?;
        let mut writer = PackedWriter::default();
        writer
            .bytes
            .try_reserve_exact(len)
            .map_err(|_| TefError::AllocationFailed)?;

        writer.write(&TEF_MAGIC);
        writer.write_int(TEF_VERSION, 3);
        writer.write_int(self.entry, 27);
        writer.write_int(self.segments.len() as i64, 30);
        for segment in &self.segments {
            writer.write_int(segment.address, 27);
            writer.write_int(segment.memory_size, 30);
            writer.write_int(segment.data.len() as i64, 30);
            writer.write(&[
                Trit::from(segment.perms.read),
                Trit::from(segment.perms.write),
                Trit::from(segment.perms.exec),
            ]);
            writer.write(&segment.data);
        }
        Ok(writer.finish())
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
        Ok(Vm::new(self.to_memory()?, self.entry))
    }

    fn validated_index(&self) -> Result<SegmentIndex, TefError> {
        validate_segment_count(self.segments.len() as i128)?;
        let mut index = SegmentIndex::new();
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
        }
        self.validate_entry(&index)?;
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

struct PackedReader<'a> {
    bytes: &'a [u8],
    position: u128,
    block: [Trit; 5],
}

impl PackedReader<'_> {
    fn remaining(&self) -> u128 {
        self.bytes.len() as u128 * 5 - self.position
    }

    fn require(&self, required_trits: u128) -> Result<(), TefError> {
        let remaining_trits = self.remaining();
        if remaining_trits < required_trits {
            return Err(TefError::UnexpectedEof {
                required_trits,
                remaining_trits,
            });
        }
        Ok(())
    }

    fn read_trit(&mut self) -> Result<Trit, TefError> {
        let slot = (self.position % 5) as usize;
        if slot == 0 {
            self.require(1)?;
            let offset = (self.position / 5) as usize;
            let byte = self.bytes[offset];
            self.block =
                unpack_5trits(byte).map_err(|_| TefError::InvalidPackedByte { offset, byte })?;
        }
        self.position += 1;
        Ok(self.block[slot])
    }

    fn read<const WIDTH: usize>(&mut self) -> Result<[Trit; WIDTH], TefError> {
        let mut trits = [0; WIDTH];
        for trit in &mut trits {
            *trit = self.read_trit()?;
        }
        Ok(trits)
    }

    fn read_int<const WIDTH: usize>(&mut self) -> Result<i64, TefError> {
        Ok(decode_balanced_i64(&self.read::<WIDTH>()?)
            .expect("valid packed integer field up to 30T"))
    }

    fn finish(self) -> Result<(), TefError> {
        let used_bytes = self.position.div_ceil(5) as usize;
        if self.bytes.len() != used_bytes {
            return Err(TefError::TrailingBytes {
                count: self.bytes.len() - used_bytes,
            });
        }
        let start = (self.position % 5) as usize;
        if start != 0
            && let Some(offset) = self.block[start..].iter().position(|&trit| trit != 0)
        {
            return Err(TefError::NonzeroPadding {
                trit_offset: self.position + offset as u128,
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct PackedWriter {
    bytes: Vec<u8>,
    block: [Trit; 5],
    used: usize,
}

impl PackedWriter {
    fn write(&mut self, trits: &[Trit]) {
        for &trit in trits {
            self.block[self.used] = trit;
            self.used += 1;
            if self.used == 5 {
                self.bytes.push(pack_5trits(self.block));
                self.block = [0; 5];
                self.used = 0;
            }
        }
    }

    fn write_int(&mut self, value: i64, width: usize) {
        self.write(&encode_balanced_i64(value, width).expect("validated TEF integer field"));
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used != 0 {
            self.bytes.push(pack_5trits(self.block));
        }
        self.bytes
    }
}

#[cfg(test)]
mod tests;
