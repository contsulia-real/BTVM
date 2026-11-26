//! Ternary Executable Format (TEF) images and their 5-trit byte representation.

use std::collections::BTreeMap;
use std::fmt;

use crate::core::{
    decode_balanced_i64, encode_balanced_i64, pack_5trits, unpack_5trits, validate_trit, Trit, H, M,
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
    if let Some((_, &(previous_end, other))) = index.range(..address).next_back() {
        if previous_end > address {
            return Err(TefError::OverlappingSegments { segment, other });
        }
    }
    if let Some((&next_start, &(_, other))) = index.range(address..).next() {
        if next_start < end {
            return Err(TefError::OverlappingSegments { segment, other });
        }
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
        if let Some((_, &(end, segment))) = index.range(..=entry).next_back() {
            if entry < end {
                return if self.segments[segment].perms.exec {
                    Ok(())
                } else {
                    Err(TefError::NonExecutableEntry(entry))
                };
            }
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
        if start != 0 {
            if let Some(offset) = self.block[start..].iter().position(|&trit| trit != 0) {
                return Err(TefError::NonzeroPadding {
                    trit_offset: self.position + offset as u128,
                });
            }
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
mod tests {
    use super::*;
    use crate::core::{Width, BANK_SIZE, ZERO_PACKED_BYTE};
    use crate::isa::{encode_instruction, Instruction, Opcode};
    use crate::vm::{ExecState, Fault, FaultKind};

    const RX: Permissions = Permissions {
        read: true,
        write: false,
        exec: true,
    };
    const RW: Permissions = Permissions {
        read: true,
        write: true,
        exec: false,
    };
    const ENTRY: usize = 12;
    const COUNT: usize = 39;
    const ADDRESS: usize = 69;
    const MEMORY_SIZE: usize = 96;
    const DATA_SIZE: usize = 126;
    const PERMISSIONS: usize = 156;

    fn system(opcode: Opcode) -> Vec<Trit> {
        encode_instruction(&Instruction {
            opcode,
            mode: crate::isa::InstructionMode::Int(Width::W27),
            operands: vec![],
        })
    }

    fn halt_program() -> TefProgram {
        TefProgram {
            entry: 0,
            segments: vec![TefSegment {
                address: 0,
                memory_size: 6,
                perms: RX,
                data: system(Opcode::HALT),
            }],
        }
    }

    fn rewrite_field(bytes: &mut [u8], start: usize, width: usize, value: i64) {
        let trits = encode_balanced_i64(value, width).unwrap();
        for (position, trit) in (start..).zip(trits) {
            let byte = &mut bytes[position / 5];
            let mut block = unpack_5trits(*byte).unwrap();
            block[position % 5] = trit;
            *byte = pack_5trits(block);
        }
    }

    fn reject_field(bytes: &[u8], start: usize, width: usize, value: i64, error: TefError) {
        let mut modified = bytes.to_vec();
        rewrite_field(&mut modified, start, width, value);
        assert_eq!(TefProgram::from_bytes(&modified), Err(error));
    }

    fn reject_program(program: &TefProgram, error: TefError) {
        assert_eq!(program.validate().as_ref().err(), Some(&error));
        assert_eq!(program.to_bytes().as_ref().err(), Some(&error));
        assert_eq!(program.to_memory().as_ref().err(), Some(&error));
        assert_eq!(Vm::load(program).as_ref().err(), Some(&error));
    }

    #[test]
    fn halt_matches_the_canonical_bytes() {
        let expected = [
            59, 184, 121, 121, 121, 121, 121, 202, 121, 121, 121, 121, 121, 121, 121, 121, 121,
            121, 121, 139, 121, 121, 121, 121, 121, 139, 121, 121, 121, 121, 121, 151, 132,
        ];
        let program = halt_program();
        assert_eq!(program.to_bytes().unwrap(), expected);
        assert_eq!(TefProgram::from_bytes(&expected).unwrap(), program);
    }

    #[test]
    fn round_trip_preserves_declaration_order_and_loads_sparse_memory() {
        let code = [system(Opcode::NOP), system(Opcode::HALT)].concat();
        let bank_end = BANK_SIZE / 2;
        assert_eq!((bank_end + H).rem_euclid(BANK_SIZE), BANK_SIZE - 1);
        let protected = BANK_SIZE * 2;
        let reserved = -BANK_SIZE * 2;
        let program = TefProgram {
            entry: -2,
            segments: vec![
                TefSegment {
                    address: bank_end,
                    memory_size: 3,
                    perms: RW,
                    data: vec![1, -1, 1],
                },
                TefSegment {
                    address: protected,
                    memory_size: 2,
                    perms: Permissions::default(),
                    data: vec![-1],
                },
                TefSegment {
                    address: -2,
                    memory_size: code.len() as i64,
                    perms: RX,
                    data: code.clone(),
                },
                TefSegment {
                    address: reserved,
                    memory_size: BANK_SIZE,
                    perms: RW,
                    data: vec![],
                },
            ],
        };
        let bytes = program.to_bytes().unwrap();
        let parsed = TefProgram::from_bytes(&bytes).unwrap();
        assert_eq!(parsed, program);
        assert_eq!(parsed.to_bytes().unwrap(), bytes);

        let mut vm = Vm::load(&parsed).unwrap();
        assert_eq!(vm.pc(), -2);
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.fault(), None);
        let order = [3, 2, 0, 1];
        assert_eq!(
            vm.memory().regions(),
            order.map(|index| {
                let segment = &program.segments[index];
                MemoryRegion {
                    start: segment.address,
                    len: segment.memory_size,
                    perms: segment.perms,
                }
            })
        );
        assert_eq!(vm.inspect_memory(-2, code.len()), Ok(code));
        assert_eq!(
            vm.memory().read_trits(bank_end.into(), 3),
            Ok(vec![1, -1, 1])
        );
        assert_eq!(vm.memory().read_trit(reserved.into()), Ok(0));
        assert_eq!(
            vm.memory().read_trit((reserved + BANK_SIZE - 1).into()),
            Ok(0)
        );
        assert_eq!(vm.inspect_memory(protected.into(), 2), Ok(vec![-1, 0]));
        assert_eq!(
            vm.memory().read_trit(protected.into()),
            Err(MemoryError::AccessViolation(protected))
        );
        assert_eq!(vm.step(), ExecState::Running);
        assert_eq!(vm.pc(), 4);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.pc(), 4);
        assert_eq!(vm.fault(), None);
    }

    #[test]
    fn physical_length_and_padding_are_exact_for_each_remainder() {
        for remainder in 0..5 {
            let mut program = halt_program();
            program.segments[0].data.extend(vec![1; remainder]);
            program.segments[0].memory_size += remainder as i64;
            let logical_trits = TEF_HEADER_TRITS + TEF_SEGMENT_HEADER_TRITS + 6 + remainder;
            let bytes = program.to_bytes().unwrap();
            assert_eq!(logical_trits % 5, remainder);
            assert_eq!(bytes.len(), logical_trits.div_ceil(5));
            assert_eq!(TefProgram::from_bytes(&bytes).unwrap(), program);

            let mut long = bytes.clone();
            long.push(ZERO_PACKED_BYTE);
            assert_eq!(
                TefProgram::from_bytes(&long),
                Err(TefError::TrailingBytes { count: 1 })
            );
            assert!(matches!(
                TefProgram::from_bytes(&bytes[..bytes.len() - 1]),
                Err(TefError::UnexpectedEof { .. })
            ));
            for offset in logical_trits..bytes.len() * 5 {
                for trit in [-1, 1] {
                    reject_field(
                        &bytes,
                        offset,
                        1,
                        trit,
                        TefError::NonzeroPadding {
                            trit_offset: offset as u128,
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn rejects_every_invalid_packed_byte_when_consumed() {
        let mut program = halt_program();
        program.segments[0].data.pop();
        let bytes = program.to_bytes().unwrap();
        // Cover the file header, a segment header and the final data/padding block.
        for offset in [0, 14, bytes.len() - 1] {
            for byte in 243..=255 {
                let mut malformed = bytes.clone();
                malformed[offset] = byte;
                assert_eq!(
                    TefProgram::from_bytes(&malformed),
                    Err(TefError::InvalidPackedByte { offset, byte })
                );
            }
        }
    }

    #[test]
    fn rejects_short_headers_magic_versions_and_counts() {
        let bytes = halt_program().to_bytes().unwrap();
        for len in 0..TEF_HEADER_TRITS.div_ceil(5) {
            assert_eq!(
                TefProgram::from_bytes(&bytes[..len]),
                Err(TefError::UnexpectedEof {
                    required_trits: TEF_HEADER_TRITS as u128,
                    remaining_trits: len as u128 * 5,
                })
            );
        }
        reject_field(&bytes, 0, 1, 0, TefError::InvalidMagic);
        for version in [0, -1, 2] {
            reject_field(&bytes, 9, 3, version, TefError::UnsupportedVersion(version));
        }
        for count in [0, -1, M + 1] {
            reject_field(
                &bytes,
                COUNT,
                30,
                count,
                TefError::InvalidSegmentCount(count.into()),
            );
        }
        let mut empty = halt_program();
        empty.segments.clear();
        reject_program(&empty, TefError::InvalidSegmentCount(0));
    }

    #[test]
    fn checks_header_and_data_budgets_before_allocation() {
        let bytes = halt_program().to_bytes().unwrap();
        let mut header = bytes[..TEF_HEADER_TRITS.div_ceil(5)].to_vec();
        for count in [1, 1_000_000, M] {
            reject_field(
                &header,
                COUNT,
                30,
                count,
                TefError::InsufficientSegmentHeaders {
                    count,
                    remaining_trits: 1,
                },
            );
        }
        // The budget check precedes unpacking any following segment bytes.
        rewrite_field(&mut header, COUNT, 30, M);
        header.push(255);
        assert_eq!(
            TefProgram::from_bytes(&header),
            Err(TefError::InsufficientSegmentHeaders {
                count: M,
                remaining_trits: 6
            })
        );

        let mut huge_data = bytes;
        rewrite_field(&mut huge_data, ADDRESS, 27, -H);
        rewrite_field(&mut huge_data, MEMORY_SIZE, 30, M);
        reject_field(
            &huge_data,
            DATA_SIZE,
            30,
            M,
            TefError::UnexpectedEof {
                required_trits: M as u128,
                remaining_trits: 6,
            },
        );

        let mut two_segments = halt_program();
        two_segments.segments[0].data.clear();
        two_segments.segments.push(TefSegment {
            address: 6,
            memory_size: 1,
            perms: RW,
            data: vec![],
        });
        reject_field(
            &two_segments.to_bytes().unwrap(),
            DATA_SIZE,
            30,
            2,
            TefError::UnexpectedEof {
                required_trits: 92,
                remaining_trits: 91,
            },
        );
    }

    #[test]
    fn rejects_invalid_segment_dimensions_and_trits() {
        let bytes = halt_program().to_bytes().unwrap();
        for size in [0, -1, M + 1] {
            let error = TefError::InvalidMemorySize { segment: 0, size };
            reject_field(&bytes, MEMORY_SIZE, 30, size, error.clone());
            let mut program = halt_program();
            program.segments[0].memory_size = size;
            reject_program(&program, error);
        }
        for size in [-1, 7] {
            reject_field(
                &bytes,
                DATA_SIZE,
                30,
                size,
                TefError::InvalidDataSize {
                    segment: 0,
                    size: size.into(),
                    memory_size: 6,
                },
            );
        }
        reject_field(
            &bytes,
            ADDRESS,
            27,
            H - 4,
            TefError::SegmentEndOutOfRange {
                segment: 0,
                end: H + 1,
            },
        );
        for offset in PERMISSIONS..PERMISSIONS + 3 {
            reject_field(
                &bytes,
                offset,
                1,
                -1,
                TefError::InvalidPermissionTrit {
                    segment: 0,
                    trit: -1,
                },
            );
        }

        let mut program = halt_program();
        for address in [-H - 1, H + 1] {
            program.segments[0].address = address;
            reject_program(
                &program,
                TefError::InvalidSegmentAddress {
                    segment: 0,
                    address,
                },
            );
        }
        program.segments[0].address = H - 4;
        reject_program(
            &program,
            TefError::SegmentEndOutOfRange {
                segment: 0,
                end: H + 1,
            },
        );
        program.segments[0].address = 0;
        program.segments[0].data.push(0);
        reject_program(
            &program,
            TefError::InvalidDataSize {
                segment: 0,
                size: 7,
                memory_size: 6,
            },
        );
        program.segments[0].data.pop();
        for trit in [-2, 2] {
            program.segments[0].data[3] = trit;
            reject_program(
                &program,
                TefError::InvalidDataTrit {
                    segment: 0,
                    offset: 3,
                    trit,
                },
            );
        }
    }

    #[test]
    fn detects_overlap_with_either_neighbor_and_allows_adjacency() {
        let error = TefError::OverlappingSegments {
            segment: 1,
            other: 0,
        };
        let mut program = halt_program();
        program.segments.push(TefSegment {
            address: 6,
            memory_size: 3,
            perms: RW,
            data: vec![],
        });
        let bytes = program.to_bytes().unwrap();
        assert_eq!(TefProgram::from_bytes(&bytes).unwrap(), program);

        let second_address = ADDRESS + TEF_SEGMENT_HEADER_TRITS + program.segments[0].data.len();
        for address in [-2, 0, 5] {
            reject_field(&bytes, second_address, 27, address, error.clone());
            program.segments[1].address = address;
            reject_program(&program, error.clone());
        }
    }

    #[test]
    fn rejects_out_of_range_unmapped_and_non_executable_entries() {
        let mut program = halt_program();
        let bytes = program.to_bytes().unwrap();
        for entry in [-H - 1, H + 1] {
            program.entry = entry;
            reject_program(&program, TefError::InvalidEntry(entry));
        }
        for entry in [-1, 6] {
            reject_field(&bytes, ENTRY, 27, entry, TefError::UnmappedEntry(entry));
            program.entry = entry;
            reject_program(&program, TefError::UnmappedEntry(entry));
        }
        program.entry = 0;
        program.segments[0].perms = RW;
        reject_program(&program, TefError::NonExecutableEntry(0));
        reject_field(&bytes, PERMISSIONS, 3, 4, TefError::NonExecutableEntry(0));
    }

    #[test]
    fn accepts_uninitialized_executable_entries_at_both_address_limits() {
        let mut program = TefProgram {
            entry: -H,
            segments: vec![TefSegment {
                address: -H,
                memory_size: M,
                perms: Permissions {
                    exec: true,
                    ..Permissions::default()
                },
                data: vec![],
            }],
        };
        for entry in [-H, H] {
            program.entry = entry;
            let bytes = program.to_bytes().unwrap();
            assert_eq!(
                bytes.len(),
                (TEF_HEADER_TRITS + TEF_SEGMENT_HEADER_TRITS).div_ceil(5)
            );
            let parsed = TefProgram::from_bytes(&bytes).unwrap();
            assert_eq!(parsed, program);
            let vm = parsed.load_vm().unwrap();
            assert_eq!(vm.pc(), entry);
            assert_eq!(vm.exec_state(), ExecState::Running);
            assert_eq!(vm.fault(), None);
            assert_eq!(vm.memory().fetch_trits(entry.into(), 1), Ok(vec![0]));
        }
    }

    #[test]
    fn illegal_instruction_is_rejected_at_execution_time() {
        let mut program = halt_program();
        // Opcode 2 is reserved and has a 4T field value of 2 - 40.
        program.segments[0].data[..4].copy_from_slice(&encode_balanced_i64(2 - 40, 4).unwrap());
        let parsed = TefProgram::from_bytes(&program.to_bytes().unwrap()).unwrap();
        let mut vm = Vm::load(&parsed).unwrap();
        assert_eq!(vm.exec_state(), ExecState::Running);
        assert_eq!(vm.fault(), None);
        assert_eq!(vm.run(), ExecState::Faulted);
        assert_eq!(
            vm.fault(),
            Some(&Fault {
                kind: FaultKind::IllegalInstruction,
                pc: 0,
                detail: None
            })
        );
    }
}
