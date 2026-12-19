use super::*;
use crate::core::{
    BANK_SIZE, Width, ZERO_PACKED_BYTE, encode_balanced_i64, pack_5trits, unpack_5trits,
};
use crate::isa::{Instruction, Opcode, encode_instruction};
use crate::memory::MemoryError;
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
    TefProgram::new(
        0,
        vec![TefSegment {
            address: 0,
            memory_size: 6,
            perms: RX,
            data: system(Opcode::HALT),
        }],
    )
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
        59, 184, 121, 121, 121, 121, 121, 202, 121, 121, 121, 121, 121, 121, 121, 121, 121, 121,
        121, 139, 121, 121, 121, 121, 121, 139, 121, 121, 121, 121, 121, 151, 132,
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
    let program = TefProgram::new(
        -2,
        vec![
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
    );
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
    for version in [0, -1, 3] {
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
    let mut program = TefProgram::new(
        -H,
        vec![TefSegment {
            address: -H,
            memory_size: M,
            perms: Permissions {
                exec: true,
                ..Permissions::default()
            },
            data: vec![],
        }],
    );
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

#[test]
fn tef_v2_round_trips_meta_needs_imports_and_content_hash() {
    use crate::pkg_meta::{ContentHash, DynaImport, DynaNeed, PackageMeta, SemVer};

    let mut prog = TefProgram {
        entry: 0,
        segments: vec![
            TefSegment {
                address: 0,
                memory_size: 6,
                perms: RX,
                data: system(Opcode::HALT),
            },
            TefSegment {
                address: -4096,
                memory_size: 81,
                perms: RW,
                data: vec![0; 54],
            },
        ],
        meta: Some(PackageMeta::new(
            "demo_app",
            SemVer::new(1, 4, 2),
            ContentHash::ZERO,
        )),
        permissions: crate::perm::PermissionManifest::new(vec![
            "net:connect:127.0.0.1:8080".into(),
            "fs:read:assets".into(),
        ])
        .unwrap(),
        dyna_needs: vec![DynaNeed {
            name: "math_dll".into(),
            version_req: "^1.0.0".into(),
            preferred_hash: ContentHash::ZERO,
        }],
        dyna_imports: vec![DynaImport {
            need_idx: 0,
            symbol: "add2".into(),
            abi_fingerprint: 777,
            slot_seg_idx: 1,
            slot_offset: 27,
        }],
    };
    let hash = prog.finalize_hash().unwrap();
    assert!(!hash.is_zero());
    assert_eq!(prog.format_version(), crate::tef::TEF_VERSION_V2);

    let bytes = prog.to_bytes().unwrap();
    let parsed = TefProgram::from_bytes(&bytes).unwrap();
    assert_eq!(parsed, prog);
    assert_eq!(parsed.compute_content_hash().unwrap(), hash);

    // Tampering with a permission rule changes compute_content_hash().
    let mut tampered = parsed.clone();
    tampered.permissions = crate::perm::PermissionManifest::new(vec!["net:all".into()]).unwrap();
    assert_ne!(tampered.compute_content_hash().unwrap(), hash);
}
