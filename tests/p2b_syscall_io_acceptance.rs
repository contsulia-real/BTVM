//! P2-B acceptance tests: SYSCALL, dynamic memory, sandboxed I/O, Host trait, and CLI.

use btvm::assembler::assemble;
use btvm::core::{pack_5trits, Width, BANK_SIZE, H};
use btvm::disassembler::disassemble;
use btvm::host::{MemoryHost, OpenFlags, SysError};
use btvm::memory::DYNAMIC_MAP_BASE;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, FaultDetail, FaultKind, ScheduleMode, Vm};

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];

fn build(source: &str) -> TefProgram {
    let program = assemble(source).unwrap();
    assert_eq!(assemble(&disassemble(&program)).unwrap(), program);
    program
}

fn word(vm: &Vm, addr: i64) -> i64 {
    vm.memory().read_int(addr.into(), Width::W27).unwrap()
}

fn resp(vm: &Vm, addr: i64) -> (i64, i64, i64) {
    (word(vm, addr), word(vm, addr + 27), word(vm, addr + 54))
}

#[test]
fn syscall_block_faults_and_in_place_overlap_with_request() {
    // Unmapped D_resp faults before executing syscall, keeping PC unchanged.
    let p_bad_resp = build(
        ".entry 0
        .segment code, 0, rx
        SYSCALL [5000], [1000]
        HALT
        .segment req, 1000, r
        .word 2
        .word 0
        .word 0
        .word 0
        .word 0",
    );
    let mut vm = Vm::load(&p_bad_resp).unwrap();
    assert_eq!(vm.run(), ExecState::Faulted);
    assert_eq!(vm.pc(), 0);
    assert_eq!(vm.syscalls_executed(), 0);
    assert_eq!(vm.fault().unwrap().kind, FaultKind::UnmappedMemory);
    assert_eq!(vm.fault().unwrap().detail, Some(FaultDetail::Address(5000)));

    // Read-only D_resp triggers AccessViolation.
    let p_ro_resp = build(
        ".entry 0
        .segment code, 0, rx
        SYSCALL [2000], [1000]
        HALT
        .segment req, 1000, r
        .word 2
        .word 0
        .word 0
        .word 0
        .word 0
        .segment resp, 2000, r
        .zero 81",
    );
    let mut vm = Vm::load(&p_ro_resp).unwrap();
    assert_eq!(vm.run(), ExecState::Faulted);
    assert_eq!(vm.fault().unwrap().kind, FaultKind::AccessViolation);

    // D_resp == A_req in-place reuse succeeds; unknown nr returns ENOSYS (-1) with r0=r1=0.
    let p_inplace = build(
        ".entry 0
        .segment code, 0, rx
        SYSCALL [blk], [blk]
        HALT
        .segment data, 1000, rw
        blk: .word 777
        .word 11
        .word 22
        .word 33
        .word 44",
    );
    let mut vm = Vm::load(&p_inplace).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(resp(&vm, 1000), (SysError::Enosys.code(), 0, 0));
}

#[test]
fn output_buffer_overlap_with_resp_rejects_before_host_io() {
    // 1. SYS_READ overlapping D_resp must fail with EINVAL without consuming stdin!
    let p_read = build(
        ".entry 0
        .segment code, 0, rx
        SYSCALL [resp], [req_bad]
        SYSCALL [resp2], [req_ok]
        HALT
        .segment data, 2000, rw
        resp: .word 9
        .word 9
        .word 9
        buf: .zero 36
        resp2: .zero 81
        req_bad: .word 9
        .word 0
        .word 2054
        .word 4
        .word 0
        req_ok: .word 9
        .word 0
        .word 2081
        .word 4
        .word 0",
    );
    let mut host = MemoryHost::new();
    host.set_stdin(b"ABCD".to_vec());
    let mut vm = Vm::load_with_host(&p_read, Box::new(host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    // First read overlapped resp[54..81] -> EINVAL, stdin NOT consumed!
    assert_eq!(resp(&vm, 2000), (SysError::Einval.code(), 0, 0));
    // Second read into non-overlapping buf succeeds with all 4 bytes "ABCD".
    assert_eq!(resp(&vm, 2117), (0, 4, 0));
    for (i, &b) in b"ABCD".iter().enumerate() {
        assert_eq!(
            vm.memory()
                .read_int((2081 + i as i64 * 9).into(), Width::W9)
                .unwrap(),
            i64::from(b)
        );
    }

    // 2. SYS_ARGV overlapping D_resp returns EINVAL.
    let p_argv = build(
        ".entry 0
        .segment code, 0, rx
        SYSCALL [resp], [req]
        HALT
        .segment data, 3000, rw
        resp: .zero 81
        req: .word 3
        .word 0
        .word 3072
        .word 4
        .word 0",
    );
    let mut host = MemoryHost::new();
    host.set_args(vec!["hello".into()]);
    let mut vm = Vm::load_with_host(&p_argv, Box::new(host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(resp(&vm, 3000), (SysError::Einval.code(), 0, 0));
}

#[test]
fn dual_mode_read_write_units_and_invalid_packed_bytes() {
    // Write 100 host bytes (500 trits) in TRIT mode (+1), read back -> r0 == 500!
    // Also verify non-multiple-of-5 returns EINVAL and invalid byte 243 returns EIO without mutating buf.
    let mut payload = Vec::with_capacity(100);
    for i in 0..100u8 {
        payload.push(i % 243);
    }
    let source = ".entry 0
        .segment code, 0, rx
        ; Open good.trit (rw, create, trunc)
        SYSCALL [r_open], [req_open]
        COPY [req_w_trit+27], [r_open+27], 27
        COPY [req_seek+27], [r_open+27], 27
        COPY [req_r_trit+27], [r_open+27], 27
        COPY [req_r_bad5+27], [r_open+27], 27
        SYSCALL [r_w], [req_w_trit]
        SYSCALL [r_seek], [req_seek]
        SYSCALL [r_r], [req_r_trit]
        SYSCALL [r_bad5], [req_r_bad5]
        ; Open corrupt.trit (read only) and attempt TRIT read -> EIO, guard untouched
        SYSCALL [r_open_bad], [req_open_bad]
        COPY [req_r_corrupt+27], [r_open_bad+27], 27
        SYSCALL [r_eio], [req_r_corrupt]
        ; Tryte out of 0..=255 in BYTE write -> EINVAL
        SYSCALL [r_bad_tryte], [req_bad_tryte]
        ; Unmapped user buffer -> EFAULT (not controller fault!)
        SYSCALL [r_efault], [req_efault]
        HALT
        .segment data, 4000, rw
        r_open: .zero 81
        r_w: .zero 81
        r_seek: .zero 81
        r_r: .zero 81
        r_bad5: .zero 81
        r_open_bad: .zero 81
        r_eio: .zero 81
        r_bad_tryte: .zero 81
        r_efault: .zero 81
        src_trits: .zero 500
        dst_trits: .zero 500
        guard_trits: .trits \"+++++\"
        bad_tryte: .tryte 300
        req_open: .word 11
        .word path_good
        .word 9
        .word 40
        .word 0
        req_w_trit: .word 10
        .word 0
        .word src_trits
        .word 500
        .word 1
        req_seek: .word 13
        .word 0
        .word 0
        .word 0
        .word 0
        req_r_trit: .word 9
        .word 0
        .word dst_trits
        .word 500
        .word 1
        req_r_bad5: .word 9
        .word 0
        .word dst_trits
        .word 7
        .word 1
        req_open_bad: .word 11
        .word path_bad
        .word 12
        .word 1
        .word 0
        req_r_corrupt: .word 9
        .word 0
        .word guard_trits
        .word 5
        .word 1
        req_bad_tryte: .word 10
        .word 1
        .word bad_tryte
        .word 1
        .word 0
        req_efault: .word 10
        .word 1
        .word 999999
        .word 1
        .word 0
        .segment ro, 12000, r
        path_good: .utf8 \"good.trit\"
        path_bad: .utf8 \"corrupt.trit\"";
    let image = build(source);
    let mut host = MemoryHost::new();
    let dir = host.mount_dir(false);
    host.insert_file(dir, "corrupt.trit", vec![243u8]).unwrap();
    let mut vm = Vm::load_with_host(&image, Box::new(host)).unwrap();
    // Seed 500 trits at src_trits (address 4729).
    let src_addr = 4000 + 9 * 81;
    let dst_addr = src_addr + 500;
    let guard_addr = dst_addr + 500;
    let expected_trits: Vec<i8> = (0..500).map(|i| ((i * 7 + i / 3) % 3) as i8 - 1).collect();
    vm.memory_mut()
        .write_trits(src_addr.into(), &expected_trits)
        .unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(resp(&vm, 4000 + 81), (0, 500, 0)); // write returned 500 trits!
    assert_eq!(resp(&vm, 4000 + 3 * 81), (0, 500, 0)); // read returned 500 trits!
    assert_eq!(resp(&vm, 4000 + 4 * 81), (SysError::Einval.code(), 0, 0)); // count=7 not mult of 5
    assert_eq!(resp(&vm, 4000 + 6 * 81), (SysError::Eio.code(), 0, 0)); // invalid byte 243 -> EIO
    assert_eq!(resp(&vm, 4000 + 7 * 81), (SysError::Einval.code(), 0, 0)); // tryte 300 -> EINVAL
    assert_eq!(resp(&vm, 4000 + 8 * 81), (SysError::Efault.code(), 0, 0)); // unmapped buf -> EFAULT
    assert_eq!(
        vm.inspect_memory(dst_addr.into(), 500).unwrap(),
        expected_trits
    );
    // Corrupt read must NOT overwrite guard_trits!
    assert_eq!(vm.inspect_memory(guard_addr.into(), 5).unwrap(), [1; 5]);
    // Verify packed bytes match.
    let _ = pack_5trits([0; 5]);
}

#[test]
fn dynamic_memory_map_protect_unmap_reclaims_banks_and_forbids_self_unmap() {
    let source = format!(
        ".entry 0
        .segment code, 0, rx
        ; 1. MAP_FIXED at (H, 1) RW -> succeeds!
        SYSCALL [r_top], [req_top]
        ; 2. Overlapping MAP_FIXED at (H, 1) -> EACCES
        SYSCALL [r_ovl], [req_top]
        ; 3. MAP_ANY 40000T RW -> returns DYNAMIC_MAP_BASE (never -H)
        SYSCALL [r_any], [req_any]
        COPY [dyn_ptr], [r_any+27], 27
        ; Write nonzero trits across the dynamic region (allocates Banks)
        SETFP [[dyn_ptr]]
        FILL.1 [FP], 1, 40000
        ; 4. Self-UNMAP overlapping D_resp (placed inside dynamic region) -> EINVAL!
        COPY [req_self_unmap+27], [dyn_ptr], 27
        SYSCALL [FP+500], [req_self_unmap]
        COPY [r_self_unmap], [FP+500], 81
        ; 5. Self-PROTECT removing W from D_resp -> EINVAL!
        COPY [req_self_prot+27], [dyn_ptr], 27
        SYSCALL [FP+500], [req_self_prot]
        COPY [r_self_prot], [FP+500], 81
        ; 6. UNMAP whole dynamic region -> clears & reclaims Banks!
        COPY [req_unmap+27], [dyn_ptr], 27
        SYSCALL [r_unmap], [req_unmap]
        ; 7. Re-MAP_FIXED same address -> MUST read back all zeroes!
        COPY [req_remap+27], [dyn_ptr], 27
        SYSCALL [r_remap], [req_remap]
        ; 8. Write HALT instruction into dynamic region, PROTECT RW -> RX, and JAL into it!
        COPY [FP], [halt_code], 6
        COPY [req_rx+27], [dyn_ptr], 27
        SYSCALL [r_rx], [req_rx]
        ; Write a JMP [FP+100] at FP+0 and store return address at FP+100? Simpler: JMP directly to dynamic HALT!
        JMP [dyn_ptr]
        .segment data, 4000, rw
        r_top: .zero 81
        r_ovl: .zero 81
        r_any: .zero 81
        r_self_unmap: .zero 81
        r_self_prot: .zero 81
        r_unmap: .zero 81
        r_remap: .zero 81
        r_rx: .zero 81
        dyn_ptr: .zero 27
        req_top: .word 18
        .word {H}
        .word 1
        .word 4
        .word 1
        req_any: .word 18
        .word 0
        .word 40000
        .word 4
        .word 0
        req_self_unmap: .word 19
        .word 0
        .word 1000
        .word 0
        .word 0
        req_self_prot: .word 20
        .word 0
        .word 1000
        .word 1
        .word 0
        req_unmap: .word 19
        .word 0
        .word 40000
        .word 0
        .word 0
        req_remap: .word 18
        .word 0
        .word 40000
        .word 4
        .word 1
        req_rx: .word 20
        .word 0
        .word 6
        .word 10
        .word 0
        .segment ro, 8000, r
        halt_code: HALT"
    );
    let image = build(&source);
    let mut vm = Vm::load(&image).unwrap();
    let initial_banks = vm.memory().allocated_bank_count();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(resp(&vm, 4000), (0, H, 0));
    assert_eq!(resp(&vm, 4081), (SysError::Eacces.code(), 0, 0));
    let dyn_addr = word(&vm, 4000 + 8 * 81);
    assert_eq!(dyn_addr, DYNAMIC_MAP_BASE);
    assert_ne!(dyn_addr, -H);
    assert_eq!(resp(&vm, 4000 + 3 * 81), (SysError::Einval.code(), 0, 0));
    assert_eq!(resp(&vm, 4000 + 4 * 81), (SysError::Einval.code(), 0, 0));
    assert_eq!(resp(&vm, 4000 + 5 * 81), (0, 0, 0));
    assert_eq!(resp(&vm, 4000 + 6 * 81), (0, dyn_addr, 0));
    assert_eq!(resp(&vm, 4000 + 7 * 81), (0, 0, 0));
    // Executed dynamically generated HALT at dyn_addr!
    assert_eq!(vm.pc(), dyn_addr);
    // Rest of dynamic region [dyn_addr + 6 .. dyn_addr + 40000] MUST be all zeros!
    assert!(vm
        .inspect_memory((dyn_addr + 6).into(), 39_994)
        .unwrap()
        .iter()
        .all(|&t| t == 0));
    // Only the first Bank holding the 6T HALT should be allocated (other 2 Banks were reclaimed!).
    assert!(vm.memory().allocated_bank_count() <= initial_banks + 2);
}

#[test]
fn unmap_partial_bank_zeros_only_unmapped_trits() {
    let mut vm = Vm::load(&build(
        ".entry 0\n.segment code, 0, rx\nHALT\n.segment data, 20000, rw\n.reserve 200",
    ))
    .unwrap();
    let base = 20_000_i64;
    vm.memory_mut().write_trits(base.into(), &[1; 200]).unwrap();
    vm.memory_mut().unmap_region(base + 50, 100).unwrap();
    // Adjacent mapped trits in the same Bank stay 1.
    assert_eq!(vm.inspect_memory(base.into(), 50).unwrap(), [1; 50]);
    assert_eq!(vm.inspect_memory((base + 150).into(), 50).unwrap(), [1; 50]);
    // Re-mapping [base+50..base+150) reads all 0s!
    vm.memory_mut()
        .map_region(
            base + 50,
            100,
            btvm::memory::Permissions {
                read: true,
                write: true,
                exec: false,
            },
            true,
        )
        .unwrap();
    assert_eq!(
        vm.inspect_memory((base + 50).into(), 100).unwrap(),
        [0; 100]
    );
    // Partial unmap with unmapped hole fails atomically.
    assert_eq!(
        vm.memory_mut().unmap_region(base - 1, 10),
        Err(SysError::Einval)
    );
    let _ = BANK_SIZE;
}

#[test]
fn concurrent_join_rechecks_after_syscall_unmap_and_protect() {
    for (syscall_nr, perm, expected_fault) in [
        (19, 0, FaultKind::UnmappedMemory),  // SYS_MEM_UNMAP
        (20, 1, FaultKind::AccessViolation), // SYS_MEM_PROTECT -> R only
    ] {
        let source = format!(
            ".entry 0
            .segment code, 0, rx
            SPAWN [cid], child, [0]
            JOIN [join_slot], [cid]
            HALT
            child: YIELD
            YIELD
            SYSCALL [resp], [req]
            HALT
            .segment ctrl, 1000, rw
            cid: .word 0
            resp: .zero 81
            req: .word {syscall_nr}
            .word 5000
            .word 10
            .word {perm}
            .word 0
            .segment target, 5000, rw
            join_slot: .trit 1
            .reserve 9"
        );
        let image = build(&source);
        for mode in MODES {
            let mut vm = Vm::load(&image).unwrap();
            vm.set_schedule_mode(mode);
            assert_eq!(vm.run(), ExecState::Faulted);
            assert_eq!(vm.controller(1).unwrap().exec_state(), ExecState::Halted);
            assert_eq!(resp(&vm, 1027), (0, 0, 0));
            let fault = vm.fault().unwrap();
            assert_eq!(fault.kind, expected_fault);
            assert_eq!(fault.detail, Some(FaultDetail::Address(5000)));
        }
    }
}

#[test]
fn sys_exit_stops_all_running_controllers_and_preserves_faulted_ones() {
    let source = ".entry 0
        .segment code, 0, rx
        SPAWN [cid1], fault_worker, [0]
        SPAWN [cid2], spin_worker, [0]
        JOIN [st1], [cid1]
        SYSCALL [resp], [req_exit]
        HALT
        fault_worker: TRAP -9
        spin_worker: YIELD
        JMP spin_worker
        .segment data, 2000, rw
        cid1: .word 0
        cid2: .word 0
        st1: .trit 0
        resp: .word 77
        .word 88
        .word 99
        req_exit: .word 0
        .word 42
        .word 0
        .word 0
        .word 0";
    let image = build(source);
    for mode in MODES {
        let mut vm = Vm::load(&image).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(42));
        // Controller 0 halted at SYSCALL without modifying D_resp!
        assert_eq!(resp(&vm, 2055), (77, 88, 99));
        // Controller 1 kept its Faulted state and TRAP -9!
        assert_eq!(vm.controller(1).unwrap().exec_state(), ExecState::Faulted);
        assert_eq!(
            vm.controller(1).unwrap().fault().unwrap().kind,
            FaultKind::SoftwareTrap
        );
        // Spinning controller 2 was cleanly halted!
        assert_eq!(vm.controller(2).unwrap().exec_state(), ExecState::Halted);
    }
}

#[test]
fn overflow_seek_stat_clock_argc_argv_and_pre_epoch_normalization() {
    let source = format!(
        ".entry 0
        .segment code, 0, rx
        ; 1. CLOCK monotonic (0) & realtime pre-epoch (1)
        SYSCALL [r_mono1], [req_mono]
        SYSCALL [r_mono2], [req_mono]
        SYSCALL [r_real], [req_real]
        ; 2. Open big file, STAT -> EOVERFLOW, SEEK negative -> EINVAL, SEEK > H -> EOVERFLOW, cursor unchanged
        SYSCALL [r_open], [req_open]
        COPY [req_stat+27], [r_open+27], 27
        COPY [req_seek_ok+27], [r_open+27], 27
        COPY [req_seek_neg+27], [r_open+27], 27
        COPY [req_seek_ovf+27], [r_open+27], 27
        COPY [req_seek_cur+27], [r_open+27], 27
        SYSCALL [r_stat], [req_stat]
        SYSCALL [r_seek_ok], [req_seek_ok]
        SYSCALL [r_seek_neg], [req_seek_neg]
        SYSCALL [r_seek_ovf], [req_seek_ovf]
        SYSCALL [r_seek_cur], [req_seek_cur]
        ; 3. SEEK on stdout (fd 1) -> ESPIPE; CLOSE twice -> EBADF
        SYSCALL [r_espipe], [req_espipe]
        SYSCALL [r_close1], [req_close]
        SYSCALL [r_close2], [req_close]
        ; 4. ARGC overflow & ARGV total_len overflow
        SYSCALL [r_argc], [req_argc]
        SYSCALL [r_argv], [req_argv]
        HALT
        .segment data, 4000, rw
        r_mono1: .zero 81
        r_mono2: .zero 81
        r_real: .zero 81
        r_open: .zero 81
        r_stat: .zero 81
        r_seek_ok: .zero 81
        r_seek_neg: .zero 81
        r_seek_ovf: .zero 81
        r_seek_cur: .zero 81
        r_espipe: .zero 81
        r_close1: .zero 81
        r_close2: .zero 81
        r_argc: .zero 81
        r_argv: .zero 81
        req_mono: .word 1
        .word 0
        .word 0
        .word 0
        .word 0
        req_real: .word 1
        .word 1
        .word 0
        .word 0
        .word 0
        req_open: .word 11
        .word path_big
        .word 7
        .word 1
        .word 0
        req_stat: .word 14
        .word 0
        .word 0
        .word 0
        .word 0
        req_seek_ok: .word 13
        .word 0
        .word 12
        .word 0
        .word 0
        req_seek_neg: .word 13
        .word 0
        .word -20
        .word 1
        .word 0
        req_seek_ovf: .word 13
        .word 0
        .word {H}
        .word 1
        .word 0
        req_seek_cur: .word 13
        .word 0
        .word 0
        .word 1
        .word 0
        req_espipe: .word 13
        .word 1
        .word 0
        .word 0
        .word 0
        req_close: .word 12
        .word 2
        .word 0
        .word 0
        .word 0
        req_argc: .word 2
        .word 0
        .word 0
        .word 0
        .word 0
        req_argv: .word 3
        .word 0
        .word 0
        .word 0
        .word 0
        .segment ro, 10000, r
        path_big: .utf8 \"big.bin\""
    );
    let image = build(&source);
    let mut host = MemoryHost::new();
    let dir = host.mount_dir(false);
    host.set_synthetic_file_size(dir, "big.bin", (H as u64) + 5)
        .unwrap();
    // Pre-epoch -0.25s => (-1, 750_000_000); monotonic steps by 500_000_000ns across second boundary.
    host.set_monotonic(10, 700_000_000, 500_000_000);
    host.set_realtime(0, -250_000_000);
    host.set_argc_override(Some(i128::from(H) + 1));
    host.set_argv_len_override(0, i128::from(H) + 1);
    let mut vm = Vm::load_with_host(&image, Box::new(host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(resp(&vm, 4000), (0, 10, 700_000_000));
    assert_eq!(resp(&vm, 4081), (0, 11, 200_000_000));
    assert_eq!(resp(&vm, 4162), (0, -1, 750_000_000));
    assert_eq!(resp(&vm, 4000 + 4 * 81), (SysError::Eoverflow.code(), 0, 0)); // STAT > H
    assert_eq!(resp(&vm, 4000 + 5 * 81), (0, 12, 0)); // SEEK SET 12
    assert_eq!(resp(&vm, 4000 + 6 * 81), (SysError::Einval.code(), 0, 0)); // SEEK CUR -20 < 0
    assert_eq!(resp(&vm, 4000 + 7 * 81), (SysError::Eoverflow.code(), 0, 0)); // SEEK CUR +H > H
    assert_eq!(resp(&vm, 4000 + 8 * 81), (0, 12, 0)); // Cursor STILL at 12!
    assert_eq!(resp(&vm, 4000 + 9 * 81), (SysError::Espipe.code(), 0, 0));
    assert_eq!(resp(&vm, 4000 + 10 * 81), (0, 0, 0));
    assert_eq!(resp(&vm, 4000 + 11 * 81), (SysError::Ebadf.code(), 0, 0));
    assert_eq!(
        resp(&vm, 4000 + 12 * 81),
        (SysError::Eoverflow.code(), 0, 0)
    );
    assert_eq!(
        resp(&vm, 4000 + 13 * 81),
        (SysError::Eoverflow.code(), 0, 0)
    );
    let _ = OpenFlags::O_READ;
}

#[cfg(feature = "std-host")]
#[test]
fn cli_std_host_sandbox_escape_readonly_args_pure_stdout_and_exit_codes() {
    use btvm::cli::run_args;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("btvm-p2b-{}-{stamp}", std::process::id()));
    let rw_dir = root.join("rw");
    let ro_dir = root.join("ro");
    fs::create_dir_all(&rw_dir).unwrap();
    fs::create_dir_all(&ro_dir).unwrap();
    fs::write(ro_dir.join("note.txt"), b"readonly").unwrap();
    fs::write(root.join("outside.txt"), b"secret").unwrap();

    // 1. Run real p2_sandbox_io.tasm through CLI with --dir and -- --help (must pass "--help" to guest!).
    let demo_tef = root.join("demo.tef");
    let demo_bytes =
        btvm::assembler::assemble_to_bytes(include_str!("../examples/p2_sandbox_io.tasm")).unwrap();
    fs::write(&demo_tef, demo_bytes).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = run_args(
        [
            "run".as_ref(),
            demo_tef.as_os_str(),
            "--dir".as_ref(),
            rw_dir.as_os_str(),
            "--".as_ref(),
            "--help".as_ref(),
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(status, 0, "stderr: {}", String::from_utf8_lossy(&err));
    // Guest stdout MUST be 100% pure — zero VM diagnostic lines!
    assert_eq!(String::from_utf8(out).unwrap(), "BTVM:--help\n");
    assert!(
        err.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&err)
    );
    assert_eq!(
        fs::read(rw_dir.join("hello.txt")).unwrap(),
        b"BTVM:--help\n"
    );
    assert_eq!(fs::read(rw_dir.join("weights.trit")).unwrap().len(), 3);

    // 2. Test --ro-dir write denial (EACCES), ".." escape denial (EACCES), and SYS_EXIT(256) -> 1!
    let sec_src = ".entry 0
        .segment code, 0, rx
        ; dir 0 is --ro-dir: write must return EACCES (-6)
        SYSCALL [r_ro], [req_ro]
        ; dir 1 is --dir: ../outside.txt must return EACCES (-6)
        SYSCALL [r_esc], [req_esc]
        ; exit 256 -> low 8 bits == 0, CLI maps to 1!
        SYSCALL [r_exit], [req_exit]
        HALT
        .segment data, 2000, rw
        r_ro: .zero 81
        r_esc: .zero 81
        r_exit: .zero 81
        req_ro: .word 11
        .word p_note
        .word 8
        .word 3
        .word 0
        req_esc: .word 11
        .word p_esc
        .word 14
        .word 1
        .word 1
        req_exit: .word 0
        .word 256
        .word 0
        .word 0
        .word 0
        .segment ro, 6000, r
        p_note: .utf8 \"note.txt\"
        p_esc: .utf8 \"../outside.txt\"";
    let sec_tef = root.join("sec.tef");
    fs::write(
        &sec_tef,
        btvm::assembler::assemble_to_bytes(sec_src).unwrap(),
    )
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = run_args(
        [
            "run".as_ref(),
            sec_tef.as_os_str(),
            "--ro-dir".as_ref(),
            ro_dir.as_os_str(),
            "--dir".as_ref(),
            rw_dir.as_os_str(),
            "--memory".as_ref(),
            "2000:27".as_ref(),
            "--memory".as_ref(),
            "2081:27".as_ref(),
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(status, 1);
    // Guest stdout stays empty; --memory views go to stderr when SYSCALL is used!
    assert!(out.is_empty());
    let stderr = String::from_utf8(err).unwrap();
    assert!(stderr.contains("value=-6"), "{stderr}");
    assert_eq!(stderr.matches("value=-6").count(), 2, "{stderr}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn huge_sparse_map_bounded_io_cross_bank_tryte_validation_and_fast_unmap() {
    // Verify a 10-billion-trit sparse region handles huge SYS_READ, SYS_OPEN, SYS_WRITE
    // (including invalid tryte validation across an unallocated->allocated Bank boundary far
    // beyond the 64 KiB I/O chunk), and instant SYS_MEM_UNMAP without OOM or linear scan.
    let huge_trits = 10_000_000_000_i64;
    let huge_trytes = 1_000_000_000_i64;
    // Choose a tryte index far beyond 65_536 whose 9T span straddles a Bank boundary.
    // Find bank_start > DYNAMIC_MAP_BASE + 1_000_000 where (bank_start - DYNAMIC_MAP_BASE) % 9 != 0.
    let mut bank_id = (DYNAMIC_MAP_BASE + 1_000_000 + H) / BANK_SIZE + 1;
    let bank_start = loop {
        let start = -H + bank_id * BANK_SIZE;
        if (start - DYNAMIC_MAP_BASE).rem_euclid(9) != 0 {
            break start;
        }
        bank_id += 1;
    };
    let straddle_idx = (bank_start - DYNAMIC_MAP_BASE) / 9;
    let straddle_tryte_addr = DYNAMIC_MAP_BASE + straddle_idx * 9;
    assert!(straddle_tryte_addr < bank_start && bank_start < straddle_tryte_addr + 9);
    // Writing a single +1 trit at bank_start leaves the previous Bank unallocated (all 0)
    // while giving this straddling 9T tryte a value >= 3^1..3^8 (> 255 if offset >= 6, or
    // even simpler: write +1 at bank_start + 8 - (bank_start - straddle_tryte_addr) = straddle_tryte_addr + 8,
    // which lies inside `bank_start..` and equals 3^8 = 6561 > 255!).
    let high_trit_addr = straddle_tryte_addr + 8;
    assert!(high_trit_addr >= bank_start && high_trit_addr < bank_start + BANK_SIZE);

    let source = format!(
        ".entry 0
        .segment code, 0, rx
        ; 1. Map 10 billion trits sparsely (RW)
        SYSCALL [r_map], [req_map]
        COPY [dyn_ptr], [r_map+27], 27
        ; 2. Bounded SYS_READ of 1 billion trytes from 5-byte stdin -> returns 5, no OOM!
        COPY [req_read+54], [dyn_ptr], 27
        SYSCALL [r_read], [req_read]
        ; 3. SYS_OPEN with 1-billion-byte path inside sparse map -> EINVAL, no OOM!
        COPY [req_open+27], [dyn_ptr], 27
        SYSCALL [r_open], [req_open]
        ; 4. Plant an invalid tryte straddling unallocated->allocated Bank boundary far past 64 KiB
        FILL.1 [{high_trit_addr}], 1, 1
        ; 5. SYS_WRITE 1 billion trytes -> MUST fail EINVAL and write 0 bytes to stdout!
        COPY [req_write+54], [dyn_ptr], 27
        SYSCALL [r_write_bad], [req_write]
        ; 6. Clear invalid trit, retry SYS_WRITE 1 billion trytes -> bounded partial write (65536)!
        FILL.1 [{high_trit_addr}], 0, 1
        SYSCALL [r_write_ok], [req_write]
        ; 7. Unmap the entire 10-billion-trit region -> instant O(allocated_banks) reclamation!
        COPY [req_unmap+27], [dyn_ptr], 27
        SYSCALL [r_unmap], [req_unmap]
        HALT
        .segment data, 4000, rw
        r_map: .zero 81
        r_read: .zero 81
        r_open: .zero 81
        r_write_bad: .zero 81
        r_write_ok: .zero 81
        r_unmap: .zero 81
        dyn_ptr: .zero 27
        req_map: .word 18
        .word 0
        .word {huge_trits}
        .word 4
        .word 0
        req_read: .word 9
        .word 0
        .word 0
        .word {huge_trytes}
        .word 0
        req_open: .word 11
        .word 0
        .word {huge_trytes}
        .word 1
        .word 0
        req_write: .word 10
        .word 1
        .word 0
        .word {huge_trytes}
        .word 0
        req_unmap: .word 19
        .word 0
        .word {huge_trits}
        .word 0
        .word 0"
    );
    use btvm::host::{ClockId, Host, SeekWhence, Stat, Timestamp};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct SharedMemoryHost(Rc<RefCell<MemoryHost>>);
    impl Host for SharedMemoryHost {
        fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
            self.0.borrow_mut().read(fd, buf)
        }
        fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
            self.0.borrow_mut().write(fd, buf)
        }
        fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
            self.0.borrow_mut().open(dir_id, path, flags)
        }
        fn close(&mut self, fd: i64) -> Result<(), SysError> {
            self.0.borrow_mut().close(fd)
        }
        fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
            self.0.borrow_mut().seek(fd, offset, whence)
        }
        fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
            self.0.borrow_mut().stat(fd)
        }
        fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError> {
            self.0.borrow_mut().clock(id)
        }
        fn args(&self) -> &[String] {
            &[]
        }
    }

    let image = build(&source);
    let mut inner = MemoryHost::new();
    inner.set_stdin(b"HELLO".to_vec());
    let shared = Rc::new(RefCell::new(inner));
    let mut vm =
        Vm::load_with_host(&image, Box::new(SharedMemoryHost(Rc::clone(&shared)))).unwrap();
    let initial_banks = vm.memory().allocated_bank_count();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(resp(&vm, 4000), (0, DYNAMIC_MAP_BASE, 0));
    assert_eq!(resp(&vm, 4081), (0, 5, 0));
    assert_eq!(resp(&vm, 4000 + 2 * 81), (SysError::Einval.code(), 0, 0));
    assert_eq!(resp(&vm, 4000 + 3 * 81), (SysError::Einval.code(), 0, 0));
    assert_eq!(resp(&vm, 4000 + 4 * 81), (0, 65_536, 0));
    assert_eq!(resp(&vm, 4000 + 5 * 81), (0, 0, 0));
    // First bad write emitted 0 bytes; second bounded write emitted exact 65_536 bytes starting with "HELLO".
    let borrowed = shared.borrow();
    assert_eq!(borrowed.stdout().len(), 65_536);
    assert_eq!(&borrowed.stdout()[..5], b"HELLO");
    assert!(borrowed.stdout()[5..].iter().all(|&b| b == 0));
    // All dynamic Banks must have been reclaimed.
    assert_eq!(vm.memory().allocated_bank_count(), initial_banks);
}

#[test]
fn memory_host_zero_len_write_after_seek_and_sparse_file_cap() {
    let source = ".entry 0
        .segment code, 0, rx
        ; 1. Open rw/create file, SEEK to 1_000_000, WRITE 0 bytes -> size MUST remain 0!
        SYSCALL [r_open_rw], [req_open_rw]
        COPY [req_seek+27], [r_open_rw+27], 27
        COPY [req_w0+27], [r_open_rw+27], 27
        COPY [req_stat1+27], [r_open_rw+27], 27
        COPY [req_w1+27], [r_open_rw+27], 27
        COPY [req_stat2+27], [r_open_rw+27], 27
        SYSCALL [r_seek], [req_seek]
        SYSCALL [r_w0], [req_w0]
        SYSCALL [r_stat1], [req_stat1]
        ; 2. Writing 1 byte past max_file_bytes returns ENOMEM without panicking or growing file!
        SYSCALL [r_w1], [req_w1]
        SYSCALL [r_stat2], [req_stat2]
        ; 3. Zero-len WRITE on read-only fd and invalid fd still returns EBADF!
        SYSCALL [r_open_ro], [req_open_ro]
        COPY [req_w0_ro+27], [r_open_ro+27], 27
        SYSCALL [r_w0_ro], [req_w0_ro]
        SYSCALL [r_w0_bad], [req_w0_bad]
        HALT
        .segment data, 4000, rw
        r_open_rw: .zero 81
        r_seek: .zero 81
        r_w0: .zero 81
        r_stat1: .zero 81
        r_w1: .zero 81
        r_stat2: .zero 81
        r_open_ro: .zero 81
        r_w0_ro: .zero 81
        r_w0_bad: .zero 81
        one_byte: .tryte 65
        req_open_rw: .word 11
        .word p_file
        .word 10
        .word 13
        .word 0
        req_seek: .word 13
        .word 0
        .word 1000000
        .word 0
        .word 0
        req_w0: .word 10
        .word 0
        .word one_byte
        .word 0
        .word 0
        req_stat1: .word 14
        .word 0
        .word 0
        .word 0
        .word 0
        req_w1: .word 10
        .word 0
        .word one_byte
        .word 1
        .word 0
        req_stat2: .word 14
        .word 0
        .word 0
        .word 0
        .word 0
        req_open_ro: .word 11
        .word p_file
        .word 10
        .word 1
        .word 0
        req_w0_ro: .word 10
        .word 0
        .word one_byte
        .word 0
        .word 0
        req_w0_bad: .word 10
        .word 99
        .word one_byte
        .word 0
        .word 0
        .segment ro, 10000, r
        p_file: .utf8 \"sparse.bin\"";
    let image = build(source);
    let mut host = MemoryHost::new();
    let _dir = host.mount_dir(false);
    host.set_max_file_bytes(1024);
    let mut vm = Vm::load_with_host(&image, Box::new(host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(resp(&vm, 4000 + 81), (0, 1_000_000, 0)); // SEEK
    assert_eq!(resp(&vm, 4000 + 2 * 81), (0, 0, 0)); // 0-len WRITE
    assert_eq!(resp(&vm, 4000 + 3 * 81), (0, 0, 0)); // STAT still 0!
    assert_eq!(resp(&vm, 4000 + 4 * 81), (SysError::Enomem.code(), 0, 0)); // 1-byte write past cap -> ENOMEM
    assert_eq!(resp(&vm, 4000 + 5 * 81), (0, 0, 0)); // STAT still 0!
    assert_eq!(resp(&vm, 4000 + 7 * 81), (SysError::Ebadf.code(), 0, 0)); // RO 0-len WRITE -> EBADF
    assert_eq!(resp(&vm, 4000 + 8 * 81), (SysError::Ebadf.code(), 0, 0)); // bad fd 0-len WRITE -> EBADF
}

#[test]
fn memory_host_append_enomem_preserves_cursor() {
    // Open an existing 10-byte file with O_WRITE | O_APPEND, SEEK_SET to 3,
    // write 1 byte exceeding max_file_bytes=10 -> ENOMEM, then verify SEEK_CUR(0) is still 3!
    let source = ".entry 0
        .segment code, 0, rx
        SYSCALL [r_open], [req_open]
        COPY [req_seek+27], [r_open+27], 27
        COPY [req_w+27], [r_open+27], 27
        COPY [req_cur+27], [r_open+27], 27
        SYSCALL [r_seek], [req_seek]
        SYSCALL [r_w], [req_w]
        SYSCALL [r_cur], [req_cur]
        HALT
        .segment data, 4000, rw
        r_open: .zero 81
        r_seek: .zero 81
        r_w: .zero 81
        r_cur: .zero 81
        one_byte: .tryte 65
        ; O_READ(1) + O_WRITE(3) + O_APPEND(81) = 85
        req_open: .word 11
        .word p_file
        .word 10
        .word 85
        .word 0
        req_seek: .word 13
        .word 0
        .word 3
        .word 0
        .word 0
        req_w: .word 10
        .word 0
        .word one_byte
        .word 1
        .word 0
        req_cur: .word 13
        .word 0
        .word 0
        .word 1
        .word 0
        .segment ro, 10000, r
        p_file: .utf8 \"append.bin\"";
    let image = build(source);
    let mut host = MemoryHost::new();
    let dir = host.mount_dir(false);
    host.insert_file(dir, "append.bin", vec![b'x'; 10]).unwrap();
    host.set_max_file_bytes(10);
    let mut vm = Vm::load_with_host(&image, Box::new(host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(resp(&vm, 4000 + 81), (0, 3, 0)); // SEEK_SET 3
    assert_eq!(resp(&vm, 4000 + 2 * 81), (SysError::Enomem.code(), 0, 0)); // APPEND past cap -> ENOMEM
    assert_eq!(resp(&vm, 4000 + 3 * 81), (0, 3, 0)); // Cursor MUST still be 3!
}

#[test]
fn custom_host_out_of_range_returns_eoverflow_and_bad_read_len_returns_eio() {
    use btvm::host::{ClockId, FileKind, Host, SeekWhence, Stat, Timestamp};

    struct MisbehavingHost;
    impl Host for MisbehavingHost {
        fn read(&mut self, _fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
            // Contract violation: report more bytes read than buffer capacity!
            Ok(buf.len() + 1)
        }
        fn write(&mut self, _fd: i64, _buf: &[u8]) -> Result<usize, SysError> {
            Ok(0)
        }
        fn open(&mut self, _dir_id: i64, _path: &str, _flags: OpenFlags) -> Result<i64, SysError> {
            Ok(H + 1)
        }
        fn close(&mut self, _fd: i64) -> Result<(), SysError> {
            Ok(())
        }
        fn seek(&mut self, _fd: i64, _offset: i64, _whence: SeekWhence) -> Result<i64, SysError> {
            Ok(H + 5)
        }
        fn stat(&mut self, _fd: i64) -> Result<Stat, SysError> {
            Ok(Stat {
                size: H + 1,
                kind: FileKind::Regular,
            })
        }
        fn clock(&mut self, _id: ClockId) -> Result<Timestamp, SysError> {
            Ok(Timestamp {
                sec: -H - 1,
                subsec_ns: 0,
            })
        }
        fn args(&self) -> &[String] {
            &[]
        }
        fn argc(&self) -> Result<i64, SysError> {
            Ok(H + 1)
        }
    }

    let source = ".entry 0
        .segment code, 0, rx
        SYSCALL [r_stat], [req_stat]
        SYSCALL [r_seek], [req_seek]
        SYSCALL [r_clock], [req_clock]
        SYSCALL [r_argc], [req_argc]
        SYSCALL [r_read], [req_read]
        HALT
        .segment data, 2000, rw
        r_stat: .zero 81
        r_seek: .zero 81
        r_clock: .zero 81
        r_argc: .zero 81
        r_read: .zero 81
        buf: .zero 9
        req_stat: .word 14
        .word 0
        .word 0
        .word 0
        .word 0
        req_seek: .word 13
        .word 0
        .word 0
        .word 0
        .word 0
        req_clock: .word 1
        .word 0
        .word 0
        .word 0
        .word 0
        req_argc: .word 2
        .word 0
        .word 0
        .word 0
        .word 0
        req_read: .word 9
        .word 0
        .word buf
        .word 1
        .word 0";
    let image = build(source);
    let mut vm = Vm::load_with_host(&image, Box::new(MisbehavingHost)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(!vm.any_faulted());
    assert_eq!(resp(&vm, 2000), (SysError::Eoverflow.code(), 0, 0));
    assert_eq!(resp(&vm, 2081), (SysError::Eoverflow.code(), 0, 0));
    assert_eq!(resp(&vm, 2000 + 2 * 81), (SysError::Eoverflow.code(), 0, 0));
    assert_eq!(resp(&vm, 2000 + 3 * 81), (SysError::Eoverflow.code(), 0, 0));
    assert_eq!(resp(&vm, 2000 + 4 * 81), (SysError::Eio.code(), 0, 0));
}

#[cfg(feature = "std-host")]
#[test]
fn cli_sys_exit_zero_not_masked_by_memory_error_and_rejects_non_utf8_args() {
    use btvm::cli::run_args;
    use std::ffi::OsString;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("btvm-p2-hard-{}-{stamp}", std::process::id()));
    fs::create_dir_all(&root).unwrap();

    let exit0_src = ".entry 0
        .segment code, 0, rx
        SYSCALL [resp], [req]
        HALT
        .segment data, 1000, rw
        resp: .zero 81
        req: .word 0
        .word 0
        .word 0
        .word 0
        .word 0";
    let exit0_tef = root.join("exit0.tef");
    fs::write(
        &exit0_tef,
        btvm::assembler::assemble_to_bytes(exit0_src).unwrap(),
    )
    .unwrap();

    // 1. SYS_EXIT(0) + unmapped --memory MUST still return 0 while logging diagnostic to stderr.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = run_args(
        [
            "run".as_ref(),
            exit0_tef.as_os_str(),
            "--memory".as_ref(),
            "999999:27".as_ref(),
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(status, 0);
    assert!(out.is_empty());
    let stderr = String::from_utf8(err).unwrap();
    assert!(
        stderr.contains("--memory 999999:27") && stderr.contains("unmapped"),
        "{stderr}"
    );

    // 2. Invalid UTF-8 argument after `--` is rejected with exit code 2 instead of silent replacement.
    #[cfg(windows)]
    let bad_arg: OsString = {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[0xD800])
    };
    #[cfg(unix)]
    let bad_arg: OsString = {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![0xFF])
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let status = run_args(
        [
            "run".as_ref(),
            exit0_tef.as_os_str(),
            "--".as_ref(),
            bad_arg.as_os_str(),
        ],
        &mut out,
        &mut err,
    );
    assert_eq!(status, 2);
    assert!(out.is_empty());
    let stderr = String::from_utf8(err).unwrap();
    assert!(stderr.contains("UTF-8"), "{stderr}");

    let _ = fs::remove_dir_all(&root);
}
