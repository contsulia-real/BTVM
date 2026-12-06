use super::*;
use crate::core::{M, PACKED_BANK_BYTES, UNPACK_5TRITS, Width, ZERO_PACKED_BYTE, unpack_5trits};

const R: Permissions = Permissions {
    read: true,
    write: false,
    exec: false,
};
const RW: Permissions = Permissions {
    read: true,
    write: true,
    exec: false,
};
const X: Permissions = Permissions {
    read: false,
    write: false,
    exec: true,
};

fn region(start: i64, len: i64, perms: Permissions) -> MemoryRegion {
    MemoryRegion { start, len, perms }
}

#[test]
fn bank_ranges_cover_boundaries_and_zero() {
    let last = M / BANK_SIZE - 1;
    let middle = last / 2;
    let boundary = -H + BANK_SIZE;
    assert_eq!(Memory::bank_range(-H, 1), 0..=0);
    assert_eq!(Memory::bank_range(H, 1), last..=last);
    assert_eq!(Memory::bank_range(-H, M), 0..=last);
    assert_eq!(Memory::bank_range(-H, BANK_SIZE), 0..=0);
    assert_eq!(Memory::bank_range(boundary - 1, 2), 0..=1);
    assert_eq!(Memory::bank_range(-1, 3), middle..=middle);
    assert_eq!(
        Memory::bank_range(-BANK_SIZE, 2 * BANK_SIZE + 1),
        middle - 1..=middle + 1
    );
}

#[test]
fn executable_region_intersections_respect_gaps_and_exclusive_ends() {
    let mut memory = Memory::new();
    assert!(!memory.intersects_exec_region(-H, M));
    for segment in [
        region(-8, 5, RW),
        region(-3, 3, X),
        region(1, 4, R),
        region(6, 2, Permissions { exec: true, ..RW }),
        region(8, 2, RW),
    ] {
        memory.add_region(segment).unwrap();
    }
    for (start, len) in [(-8, 5), (0, 6), (5, 1), (8, 3), (-H, 1), (H, 1)] {
        assert!(!memory.intersects_exec_region(start, len), "{start}, {len}");
    }
    for (start, len) in [(-3, 1), (-4, 2), (-1, 1), (-1, 2), (3, 4), (-8, 18)] {
        assert!(memory.intersects_exec_region(start, len), "{start}, {len}");
    }
}

#[test]
fn shared_writes_keep_unallocated_zero_chunks_sparse() {
    let memory = Memory::new();
    let start = -H + BANK_SIZE;
    let clear = || {
        memory.write_trit_shared_unchecked(start, 0);
        memory.write_trits_shared_unchecked(start + 1, &[0; 4]);
        memory.write_blocks_shared(start + 5, 1, true, |out| out.fill(ZERO_PACKED_BYTE));
        memory
            .write_int_shared_unchecked(start + 10, Width::W27, 0)
            .unwrap();
    };
    clear();
    assert_eq!(memory.allocated_bank_count(), 0);
    memory.write_trits_shared_unchecked(start - 1, &[0, 1]);
    memory.write_trits_shared_unchecked(start + 1, &[1; 36]);
    clear();
    assert_eq!(memory.allocated_bank_count(), 1);
    assert_eq!(memory.read_trits_array_unchecked(start), [0; 37]);
    assert_eq!(
        memory.write_int_shared_unchecked(start, Width::W1, 2),
        Err(CoreError::IntegerOutOfRange)
    );
}

#[test]
fn batched_zero_fill_clears_existing_banks_without_allocating_missing_banks() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, ScheduleMode, Vm};

    let root = 3 * BANK_SIZE - BANK_SIZE / 2 - 1;
    let child = 5 * BANK_SIZE - BANK_SIZE / 2 - 1;
    let len = 27 * 45;
    let bytes = tasm::assemble_to_bytes(&format!(
        ".entry 0
             .segment code, 0, x
             SPAWN [1000], worker, [0]
             FILL.27 [{root}], 0, 45
             JOIN [1027], [1000]
             HALT
             worker: FILL.27 [{child}], 0, 45
             HALT
             .segment control, 1000, rw
             .reserve 28
             .segment root, {}, rw
             .reserve {}
             .segment child, {child}, rw
             .reserve {len}",
        root - 1,
        len + 1,
    ))
    .unwrap();
    let program = TefProgram::from_bytes(&bytes).unwrap();
    for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
        let mut vm = Vm::load(&program).unwrap();
        vm.set_schedule_mode(mode);
        vm.memory_mut()
            .write_trits((root - 1).into(), &[1, -1])
            .unwrap();
        let initial_banks = vm.memory().allocated_bank_count();
        assert_eq!(vm.run(), ExecState::Halted);
        assert!(!vm.any_faulted());
        if mode == ScheduleMode::BankParallel {
            assert_eq!(vm.max_parallel_batch_size(), 2);
        }
        assert_eq!(vm.memory().allocated_bank_count(), initial_banks);
        assert_eq!(vm.memory().read_trit((root - 1).into()), Ok(1));
        for start in [root, child] {
            assert!(
                vm.inspect_memory(start.into(), len as usize)
                    .unwrap()
                    .iter()
                    .all(|&t| t == 0)
            );
        }
    }
}

#[test]
fn scoped_workers_write_independent_banks_and_share_cross_bank_reads() {
    fn assert_sync<T: Sync>() {}
    assert_sync::<Memory>();

    let mut memory = Memory::new();
    let cross_write = -H + BANK_SIZE - 2;
    let single_write = -H + 2 * BANK_SIZE;
    let cross_read = -H + 4 * BANK_SIZE - 2;
    let read_data = [-1, 1, 1, -1];
    memory.write_trits_array_unchecked(cross_read, &read_data);
    let memory = &memory;
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            memory.write_trits_array_shared_unchecked(cross_write, &[1, -1, 0, 1]);
            memory
                .write_int_shared_unchecked(cross_write + 4, Width::W27, -42)
                .unwrap();
        });
        scope.spawn(|| {
            barrier.wait();
            memory.write_trit_shared_unchecked(single_write, 1);
            assert_eq!(memory.read_trit_shared_unchecked(single_write), 1);
        });
        for _ in 0..2 {
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(memory.read_trits_array_unchecked(cross_read), read_data);
            });
        }
    });
    assert_eq!(
        memory.read_trits_array_unchecked(cross_write),
        [1, -1, 0, 1]
    );
    assert_eq!(memory.read_int_unchecked(cross_write + 4, Width::W27), -42);
    assert_eq!(memory.read_trit_unchecked(single_write), 1);
}

#[test]
fn shared_writes_preserve_adjacent_trits_in_the_same_packed_byte() {
    let memory = Memory::new();
    let barrier = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            memory.write_trit_shared_unchecked(-H, 1);
        });
        scope.spawn(|| {
            barrier.wait();
            memory.write_trits_array_shared_unchecked(-H + 1, &[-1]);
        });
        scope.spawn(|| {
            barrier.wait();
            memory.write_blocks_shared(-H + 5, 1, false, |bytes| bytes.fill(242));
        });
    });
    assert_eq!(memory.allocated_bank_count(), 1);
    assert_eq!(
        memory.read_trits_array_unchecked(-H),
        [1, -1, 0, 0, 0, 1, 1, 1, 1, 1]
    );
}

#[test]
fn invalid_shared_slice_preserves_only_its_valid_prefix() {
    let memory = Memory::new();
    let start = -H + BANK_SIZE - 1;
    for (data, expected, count) in [
        ([0, 0, 2, 1], [0, 0, 0, 0], 0),
        ([1, 1, 2, 1], [1, 1, 0, 0], 2),
        ([0, 0, 2, 1], [0, 0, 0, 0], 2),
    ] {
        assert!(
            std::panic::catch_unwind(|| memory.write_trits_shared_unchecked(start, &data)).is_err()
        );
        assert_eq!(memory.read_trits_array_unchecked(start), expected);
        assert_eq!(memory.allocated_bank_count(), count);
    }
}

#[test]
fn permissions_decode_in_read_write_exec_order() {
    for read in 0..=1 {
        for write in 0..=1 {
            for exec in 0..=1 {
                let perms = Permissions::try_from([read, write, exec]).unwrap();
                assert_eq!(perms.allows(AccessKind::Read), read == 1);
                assert_eq!(perms.allows(AccessKind::Write), write == 1);
                assert_eq!(perms.allows(AccessKind::Exec), exec == 1);
            }
        }
    }
    for i in 0..3 {
        let mut bits = [0; 3];
        bits[i] = -1;
        assert_eq!(
            Permissions::try_from(bits),
            Err(MemoryError::InvalidPermissionTrit(-1))
        );
    }
}

#[test]
fn packed_bank_preserves_adjacent_digits_and_tail_padding() {
    let mut bank = PackedBank::default();
    assert_eq!(std::mem::size_of::<PackedBank>(), PACKED_BANK_BYTES);
    assert!(bank.bytes.iter().all(|&byte| byte == ZERO_PACKED_BYTE));
    for offset in [0, 1, 4, 5, BANK_SIZE as usize - 1] {
        for trit in [-1, 0, 1] {
            bank.set(offset, trit);
            assert_eq!(bank.get(offset), trit);
        }
    }
    assert_eq!(unpack_5trits(bank.bytes[0]), Ok([1, 1, 0, 0, 1]));
    assert_eq!(
        unpack_5trits(bank.bytes[PACKED_BANK_BYTES - 1]),
        Ok([0, 0, 1, 0, 0])
    );
    bank.write_slice(BANK_SIZE as usize - 3, &[-1, 1, -1]);
    let mut tail = [0; 3];
    bank.read_slice(BANK_SIZE as usize - 3, &mut tail);
    assert_eq!(tail, [-1, 1, -1]);
    assert_eq!(
        unpack_5trits(bank.bytes[PACKED_BANK_BYTES - 1]),
        Ok([-1, 1, -1, 0, 0])
    );
}

#[test]
fn unpack_table_matches_all_external_encodings_at_every_phase() {
    for byte in 0..243_u8 {
        let digits = unpack_5trits(byte).unwrap();
        assert_eq!(UNPACK_5TRITS[byte as usize], digits);
        let mut bank = PackedBank::default();
        bank.write_slice(0, &digits.repeat(3));
        assert_eq!(&bank.bytes[..3], &[byte; 3]);
        for phase in 0..5 {
            let mut actual = [0; 11];
            bank.read_slice(phase, &mut actual);
            assert_eq!(actual, std::array::from_fn(|i| digits[(i + phase) % 5]));
        }
    }
}

#[test]
fn sharded_zero_vectors_keep_missing_banks_sparse_and_padding_zero() {
    use crate::tef::TefProgram;
    use crate::vm::{ExecState, ScheduleMode, Vm};
    let len = 3 * BANK_SIZE;
    let dst = -H + 2 * BANK_SIZE + 2;
    let src = dst + 8 * BANK_SIZE;
    for instruction in [
        format!("COPY [{dst}], [{src}], {len}"),
        format!("FILL.1 [{dst}], 0, {len}"),
        format!("NOT [{dst}], [{src}], {len}"),
        format!("AND [{dst}], [{src}], [{src}], {len}"),
        format!("OR [{dst}], [{src}], [{src}], {len}"),
        format!("XOR [{dst}], [{src}], [{src}], {len}"),
    ] {
        let bytes = tasm::assemble_to_bytes(&format!(
            ".entry 0
.segment code, 0, x
{instruction}
HALT
.segment dst, {dst}, rw
.reserve {len}
.segment src, {src}, r
.reserve {len}"
        ))
        .unwrap();
        let program = TefProgram::from_bytes(&bytes).unwrap();
        for mode in [ScheduleMode::RoundRobin, ScheduleMode::BankParallel] {
            let mut vm = Vm::load(&program).unwrap();
            vm.set_schedule_mode(mode);
            vm.memory_mut()
                .write_trits_unchecked(dst + BANK_SIZE - 5, &[1; 3]);
            let banks = vm.memory().allocated_bank_count();
            assert_eq!(vm.run(), ExecState::Halted);
            assert_eq!(vm.memory().allocated_bank_count(), banks);
            assert!(
                vm.inspect_memory(dst.into(), len as usize)
                    .unwrap()
                    .iter()
                    .all(|&t| t == 0)
            );
            for bank in vm
                .memory_mut()
                .banks
                .iter_mut()
                .flat_map(|shard| shard.banks.get_mut().unwrap().values_mut())
            {
                let byte = bank.get_mut().unwrap().bytes[PACKED_BANK_BYTES - 1];
                assert_eq!(&unpack_5trits(byte).unwrap()[3..], &[0, 0]);
            }
        }
    }
}

fn check_batch<const K: usize>() {
    let boundary = -H + BANK_SIZE;
    for start in [
        boundary - K as i64,
        boundary - 1,
        boundary,
        -2,
        H - K as i64 + 1,
    ] {
        let mut batched = Memory::new();
        let mut single = Memory::new();
        batched.add_region(region(-H, M, RW)).unwrap();
        let first = start - 1;
        let last = (start + K as i64).min(H);
        for addr in first..=last {
            batched.write_trit_unchecked(addr, 1);
            single.write_trit_unchecked(addr, 1);
        }
        let addr = i128::from(start);
        let data: [Trit; K] = std::array::from_fn(|i| (i % 3) as Trit - 1);
        batched.write_trits_array(addr, &data).unwrap();
        for (i, &trit) in data.iter().enumerate() {
            single.write_trit_unchecked(start + i as i64, trit);
        }
        for addr in first..=last {
            assert_eq!(
                batched.read_trit_unchecked(addr),
                single.read_trit_unchecked(addr)
            );
        }
        assert_eq!(batched.read_trits_array::<K>(addr), Ok(data));
        assert_eq!(batched.read_trits_array_unchecked::<K>(start), data);
        assert_eq!(batched.read_trits_unchecked(start, K), data);
        let mut dst = [2; K];
        batched.read_trits_into(addr, &mut dst).unwrap();
        assert_eq!(dst, data);
        batched.write_trits_array_unchecked(start, &[0; K]);
        assert_eq!(batched.read_trits_array::<K>(addr), Ok([0; K]));
    }
}

#[test]
fn batch_access_matches_single_trits_at_every_element_width() {
    check_batch::<1>();
    check_batch::<3>();
    check_batch::<9>();
    check_batch::<27>();
    check_batch::<54>();
}

#[test]
fn batch_writes_skip_unallocated_zero_chunks() {
    let mut memory = Memory::new();
    let start = -H + BANK_SIZE - 1;
    memory.write_trits_array_unchecked(start, &[0; 54]);
    memory.write_int_unchecked(start, Width::W27, 0).unwrap();
    assert!(
        memory
            .banks
            .iter()
            .all(|shard| shard.banks.read().unwrap().capacity() == 0)
    );

    let mut data = vec![0; BANK_SIZE as usize + 2];
    data[0] = 1;
    *data.last_mut().unwrap() = -1;
    memory.write_trits_unchecked(start, &data);
    assert_eq!(memory.allocated_bank_count(), 2);
    assert!(!memory.has_bank(-H + BANK_SIZE));
    let mut dst = vec![1; data.len()];
    memory.read_trits_into_unchecked(start, &mut dst);
    assert_eq!(dst, data);
    data.fill(0);
    memory.write_trits_unchecked(start, &data);
    assert_eq!(memory.allocated_bank_count(), 2);
    assert_eq!(memory.read_trits_unchecked(start, data.len()), data);
}

#[test]
fn checked_batch_access_validates_before_touching_a_buffer() {
    let mut memory = Memory::new();
    memory.load_region(region(0, 53, RW), &[1; 53]).unwrap();
    let mut dst = [-1; 54];
    assert_eq!(
        memory.read_trits_into(0, &mut dst),
        Err(MemoryError::UnmappedMemory(53))
    );
    assert_eq!(dst, [-1; 54]);
    assert_eq!(
        memory.write_trits_array(0, &dst),
        Err(MemoryError::UnmappedMemory(53))
    );
    assert_eq!(
        memory.write_trits_array(0, &[0, 2, -1]),
        Err(MemoryError::InvalidValue(CoreError::InvalidTrit(2)))
    );
    assert_eq!(memory.read_trits_array::<53>(0), Ok([1; 53]));
    assert_eq!(
        memory.read_trits_array::<0>(0),
        Err(MemoryError::InvalidLength(0))
    );
}

#[test]
fn unchecked_batch_retains_the_prefix_before_an_invalid_trit() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut memory = Memory::new();
    let start = -H;
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            memory.write_trits_unchecked(start, &[0, 2, 1]);
        }))
        .is_err()
    );
    assert_eq!(memory.allocated_bank_count(), 0);

    memory.write_trits_unchecked(start, &[1; 6]);
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            memory.write_trits_unchecked(start, &[-1, 0, 2, -1, -1, -1]);
        }))
        .is_err()
    );
    assert_eq!(
        memory.read_trits_array_unchecked::<6>(start),
        [-1, 0, 1, 1, 1, 1]
    );
}

#[test]
fn mappings_are_sorted_validated_and_nonoverlapping() {
    let mut memory = Memory::new();
    for start in [4, -4, 0] {
        memory.add_region(region(start, 4, R)).unwrap();
    }
    assert_eq!(
        memory.regions(),
        &[region(-4, 4, R), region(0, 4, R), region(4, 4, R)]
    );
    assert_eq!(
        memory.add_region(region(-5, 2, R)),
        Err(MemoryError::OverlappingRegion(-4))
    );
    assert_eq!(
        memory.add_region(region(5, 1, R)),
        Err(MemoryError::OverlappingRegion(5))
    );
    assert_eq!(
        memory.add_region(region(0, 1, R)),
        Err(MemoryError::OverlappingRegion(0))
    );
    assert_eq!(
        memory.add_region(region(8, 0, R)),
        Err(MemoryError::InvalidLength(0))
    );
    assert_eq!(
        memory.add_region(region(H, 2, R)),
        Err(MemoryError::AddressOverflow(i128::from(H) + 1))
    );
    assert_eq!(
        memory.add_region(region(-H - 1, 1, R)),
        Err(MemoryError::AddressOverflow(-i128::from(H) - 1))
    );
    assert_eq!(memory.regions().len(), 3);
}

#[test]
fn range_checks_find_the_first_fault_after_checking_both_endpoints() {
    let mut memory = Memory::new();
    memory.add_region(region(-2, 2, RW)).unwrap();
    memory.add_region(region(0, 2, R)).unwrap();
    memory.add_region(region(3, 1, R)).unwrap();
    for (start, len, access, expected) in [
        (
            -2,
            6,
            AccessKind::Write,
            Err(MemoryError::AccessViolation(0)),
        ),
        (-2, 6, AccessKind::Read, Err(MemoryError::UnmappedMemory(2))),
        (2, 2, AccessKind::Write, Err(MemoryError::UnmappedMemory(2))),
        (
            1,
            3,
            AccessKind::Write,
            Err(MemoryError::AccessViolation(1)),
        ),
        (3, 2, AccessKind::Read, Err(MemoryError::UnmappedMemory(4))),
        (-2, 4, AccessKind::Read, Ok(())),
        (-2, 2, AccessKind::Write, Ok(())),
    ] {
        assert_eq!(memory.check_range(start, len, access), expected);
    }
    let h = i128::from(H);
    for start in [i128::MIN, -h - 1, h + 8, i128::MAX] {
        assert_eq!(
            memory.check_range(start, i128::MAX, AccessKind::Write),
            Err(MemoryError::AddressOverflow(start))
        );
    }
    for start in [-h, -2, 0, h] {
        assert_eq!(
            memory.check_range(start, i128::MAX, AccessKind::Write),
            Err(MemoryError::AddressOverflow(h + 1))
        );
    }
    assert_eq!(
        memory.check_range(0, -1, AccessKind::Read),
        Err(MemoryError::InvalidLength(-1))
    );
}

#[test]
fn integer_and_slice_access_cross_zero_banks_and_adjacent_regions() {
    let mut memory = Memory::new();
    let boundary = -H + BANK_SIZE;
    for start in [boundary, 0] {
        memory.add_region(region(start - 2, 2, RW)).unwrap();
        memory.add_region(region(start, 25, RW)).unwrap();
    }
    for start in [boundary - 2, -2] {
        let addr = i128::from(start);
        assert_eq!(memory.read_int(addr, Width::W27), Ok(0));
        memory.write_int(addr, Width::W27, -H).unwrap();
        assert_eq!(memory.read_int(addr, Width::W27), Ok(-H));
        assert_eq!(memory.read_trits(addr, 27), Ok(vec![-1; 27]));
        memory.write_trits(addr, &[-1, 1, 0]).unwrap();
        assert_eq!(memory.read_int(addr, Width::W3), Ok(2));
        assert_eq!(memory.read_trit(addr + 1), Ok(1));
    }
    assert!(memory.has_bank(-H));
    assert!(memory.has_bank(-H + BANK_SIZE));
}

#[test]
fn full_address_space_stays_sparse_and_includes_both_endpoints() {
    let mut memory = Memory::new();
    memory.load_region(region(-H, M, RW), &[0; 6]).unwrap();
    assert!(
        memory
            .check_range(-i128::from(H), i128::from(M), AccessKind::Read)
            .is_ok()
    );
    for addr in [-H, 0, H] {
        assert_eq!(memory.read_trit(i128::from(addr)), Ok(0));
        memory.write_trit(i128::from(addr), 0).unwrap();
    }
    assert_eq!(memory.allocated_bank_count(), 0);
    memory.write_trit(i128::from(-H), -1).unwrap();
    memory.write_trit(i128::from(H), 1).unwrap();
    assert_eq!(memory.allocated_bank_count(), 2);
    assert_eq!(memory.read_trit(i128::from(-H)), Ok(-1));
    assert_eq!(memory.read_trit(i128::from(H)), Ok(1));
}

#[test]
fn initialization_and_failed_writes_keep_memory_consistent() {
    let mut memory = Memory::new();
    assert_eq!(
        memory.load_region(region(0, 1, R), &[0, 1]),
        Err(MemoryError::InitialDataTooLong)
    );
    assert_eq!(
        memory.load_region(region(0, 2, X), &[1, 2]),
        Err(MemoryError::InvalidValue(CoreError::InvalidTrit(2)))
    );
    assert!(memory.regions().is_empty());
    assert_eq!(memory.allocated_bank_count(), 0);

    memory.load_region(region(0, 2, RW), &[1, 0]).unwrap();
    memory.load_region(region(2, 3, X), &[-1]).unwrap();
    assert_eq!(memory.read_trit(2), Err(MemoryError::AccessViolation(2)));
    assert_eq!(memory.fetch_trits(2, 3), Ok(vec![-1, 0, 0]));
    assert_eq!(
        memory.fetch_trits(1, 2),
        Err(MemoryError::AccessViolation(1))
    );
    assert_eq!(
        memory.write_trits(0, &[0, 0, 0]),
        Err(MemoryError::AccessViolation(2))
    );
    assert_eq!(
        memory.write_trits(0, &[0, 2]),
        Err(MemoryError::InvalidValue(CoreError::InvalidTrit(2)))
    );
    assert_eq!(
        memory.write_int(0, Width::W3, 2),
        Err(MemoryError::AccessViolation(2))
    );
    assert_eq!(
        memory.write_int(0, Width::W1, 2),
        Err(MemoryError::InvalidValue(CoreError::IntegerOutOfRange))
    );
    assert_eq!(memory.read_trits(0, 2), Ok(vec![1, 0]));
}

#[test]
fn direct_packed_word_codecs_match_trit_slices_at_every_phase() {
    use crate::core::{decode_balanced_i64, encode_balanced_i64};
    use crate::memory::bank::PackedBank;

    let widths = [
        (Width::W3, vec![-13i64, -4, -1, 0, 1, 7, 13]),
        (Width::W9, vec![-9_841i64, -1_234, -1, 0, 1, 2_345, 9_841]),
        (Width::W27, vec![-H, -1_000_000_007, -1, 0, 1, 734_153, H]),
    ];

    for (width, values) in widths {
        let wt = width.trits() as usize;
        for phase in 0..5 {
            for &base in &[50 + phase, BANK_SIZE as usize - wt - phase] {
                let offset = (base / 5) * 5 + phase;
                if offset == 0 || offset + wt >= BANK_SIZE as usize {
                    continue;
                }
                let mut bank = PackedBank::default();
                bank.set(offset - 1, 1);
                bank.set(offset + wt, -1);

                for &val in &values {
                    match width {
                        Width::W3 => bank.write_w3(offset, val),
                        Width::W9 => bank.write_w9(offset, val),
                        Width::W27 => bank.write_w27(offset, val),
                        Width::W1 => unreachable!(),
                    }
                    let got = match width {
                        Width::W3 => bank.read_w3(offset),
                        Width::W9 => bank.read_w9(offset),
                        Width::W27 => bank.read_w27(offset),
                        Width::W1 => unreachable!(),
                    };
                    assert_eq!(got, val, "width={width:?} offset={offset}");
                    let mut raw = vec![0; wt];
                    bank.read_slice(offset, &mut raw);
                    assert_eq!(raw, encode_balanced_i64(val, wt).unwrap());
                    assert_eq!(decode_balanced_i64(&raw).unwrap(), val);
                    assert_eq!(bank.get(offset - 1), 1);
                    assert_eq!(bank.get(offset + wt), -1);
                }
            }
        }
    }

    // Zero writes on an unallocated bank keep allocated_bank_count == 0.
    let mut mem = Memory::new();
    mem.add_region(region(0, 100, RW)).unwrap();
    mem.write_int_valid_unchecked(13, Width::W27, 0);
    mem.write_int_valid_shared_unchecked(40, Width::W9, 0);
    assert_eq!(mem.allocated_bank_count(), 0);
    assert_eq!(mem.read_int_exclusive_unchecked(13, Width::W27), 0);
}

#[test]
fn bank_residency_and_w27_batch_cover_phases_boundaries_and_sparse_zeros() {
    use crate::memory::BankResidency;

    // Pure BankResidency transition state machine.
    let state = BankResidency::default();
    assert_eq!(state, BankResidency::HostOnly);
    assert!(state.needs_upload());
    assert!(!state.needs_download());
    assert_eq!(state.on_host_write(), BankResidency::HostOnly);

    let synced = state.on_sync_to_device();
    assert_eq!(synced, BankResidency::Synced);
    assert!(!synced.needs_upload());
    assert_eq!(synced.on_host_write(), BankResidency::HostDirty);

    let dev_dirty = synced.on_device_write();
    assert_eq!(dev_dirty, BankResidency::DeviceDirty);
    assert!(dev_dirty.needs_download());
    assert_eq!(dev_dirty.on_sync_to_host(), BankResidency::Synced);

    // Sparse zero batch writes keep allocated_bank_count == 0.
    let mut mem = Memory::new();
    mem.add_region(region(-500, 2500, RW)).unwrap();
    mem.write_w27_batch(-499, &[0; 16]);
    mem.write_w27_batch_shared(100, &[0; 16]);
    assert_eq!(mem.allocated_bank_count(), 0);

    // Memory tracks host writes on synced banks without inflating PackedBank size.
    let (bank_id, _) = Memory::bank_location(0);
    mem.write_w27_batch(0, &[42]);
    assert_eq!(mem.bank_residency(bank_id), BankResidency::HostOnly);
    mem.set_bank_residency(bank_id, BankResidency::Synced);
    assert_eq!(mem.bank_residency(bank_id), BankResidency::Synced);
    let mut scratch = [0i64; 1];
    mem.read_w27_batch_exclusive(0, &mut scratch);
    assert_eq!(mem.bank_residency(bank_id), BankResidency::Synced);
    mem.write_w27_batch(0, &[43]);
    assert_eq!(mem.bank_residency(bank_id), BankResidency::HostDirty);

    // Cross zero/Bank boundary across all 5 byte phases (-H + BANK_SIZE * k is Bank start).
    let boundary_start = (BANK_SIZE - H) - 10 * 27 - 13;
    let mut boundary_mem = Memory::new();
    boundary_mem
        .add_region(region(boundary_start - 10, 40 * 27, RW))
        .unwrap();

    let values: Vec<i64> = (0..25)
        .map(|i| match i % 5 {
            0 => H,
            1 => -H,
            2 => 0,
            3 => 123_456_789 - i * 17,
            _ => -(987_654_321 + i * 31),
        })
        .collect();

    for phase in 0..5 {
        let addr = boundary_start + phase;
        boundary_mem.write_w27_batch(addr, &values);

        let mut got_excl = vec![99; values.len()];
        boundary_mem.read_w27_batch_exclusive(addr, &mut got_excl);
        assert_eq!(got_excl, values, "exclusive mismatch at phase {phase}");

        let mut got_shared = vec![99; values.len()];
        boundary_mem.read_w27_batch(addr, &mut got_shared);
        assert_eq!(got_shared, values, "shared mismatch at phase {phase}");

        // Verify bit-for-bit parity against read_int.
        for (i, &expected) in values.iter().enumerate() {
            assert_eq!(
                boundary_mem.read_int_unchecked(addr + (i as i64) * 27, Width::W27),
                expected
            );
        }

        // Shared write path matches exclusive write path.
        let flipped: Vec<i64> = values.iter().map(|&v| -v).collect();
        boundary_mem.write_w27_batch_shared(addr, &flipped);
        boundary_mem.read_w27_batch(addr, &mut got_shared);
        assert_eq!(
            got_shared, flipped,
            "shared write mismatch at phase {phase}"
        );
    }
}
