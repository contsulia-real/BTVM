//! P2-C acceptance tests: Permission Manifest JIT elevation and WaitingIo cooperative scheduling.

use std::sync::{Arc, Mutex};

use btvm::core::Width;
use btvm::host::{MemoryHost, OpenFlags, SysError};
use btvm::perm::{MemoryPermissionStore, PermissionGrant};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, FaultKind, ScheduleMode, Vm};
use tasm::{assemble, disassemble};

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
fn manifest_fs_four_level_jit_elevation_and_hash_invalidation() {
    let mut prog = build(
        r#"
.meta "perm_demo", "0.1.0"
.perm "fs:read:assets"
.entry 0
.segment code, 0, rx
    SYSCALL [r_ok], [req_ok]
    SYSCALL [r_bad], [req_bad]
    HALT
.segment data, 2000, rw
r_ok: .zero 81
r_bad: .zero 81
req_ok:
    .word 11
    .word p_ok
    .word 15
    .word 1
    .word -1
req_bad:
    .word 11
    .word p_bad
    .word 11
    .word 1
    .word -1
p_ok: .utf8 "assets/logo.png"
p_bad: .utf8 "secrets.txt"
"#,
    );
    prog.finalize_hash().unwrap();

    let store = Arc::new(Mutex::new(MemoryPermissionStore::new()));

    // 1. Once: allowed in session 1; undeclared path fails immediately with 0 extra prompts.
    let mut host1 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    host1
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host1.insert_manifest_file("secrets.txt", b"TOP").unwrap();
    host1.set_permission_handler(|req| {
        assert_eq!(req.pkg_name, Some("perm_demo"));
        assert_eq!(req.pkg_version, Some("0.1.0"));
        assert_eq!(req.display_scope(), "fs:read assets/logo.png");
        let prompt = req.format_objective_prompt();
        assert!(prompt.contains("[btvm] 程序 perm_demo (0.1.0, sha256:"));
        assert!(prompt.contains("权限：fs:read assets/logo.png"));
        PermissionGrant::Once
    });
    let mut vm1 = Vm::load_with_host(&prog, Box::new(host1)).unwrap();
    assert_eq!(vm1.run(), ExecState::Halted);
    assert_eq!(resp(&vm1, 2000), (0, 3, 0));
    assert_eq!(resp(&vm1, 2081), (SysError::Eacces.code(), 0, 0));

    // 2. WhileInUse: persists across VM runs and obeys session_in_use().
    let mut host2 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    host2
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host2.set_permission_handler(|_| PermissionGrant::WhileInUse);
    let mut vm2 = Vm::load_with_host(&prog, Box::new(host2)).unwrap();
    assert_eq!(vm2.run(), ExecState::Halted);
    assert_eq!(resp(&vm2, 2000), (0, 3, 0));

    // Backgrounded session (in_use = false): silently denied without prompting.
    let mut host3 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    host3
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host3.set_session_in_use(false);
    host3.set_permission_handler(|_| panic!("WhileInUse background deny must not re-prompt"));
    let mut vm3 = Vm::load_with_host(&prog, Box::new(host3)).unwrap();
    assert_eq!(vm3.run(), ExecState::Halted);
    assert_eq!(resp(&vm3, 2000), (SysError::Eacces.code(), 0, 0));

    // Foreground session again (in_use = true): allowed from persisted store with 0 prompts.
    let mut host4 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    host4
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host4.set_session_in_use(true);
    host4.set_permission_handler(|_| panic!("persisted WhileInUse must not re-prompt"));
    let mut vm4 = Vm::load_with_host(&prog, Box::new(host4)).unwrap();
    assert_eq!(vm4.run(), ExecState::Halted);
    assert_eq!(resp(&vm4, 2000), (0, 3, 0));

    // 3. Always on a fresh store: succeeds even when backgrounded, invalidated on recompile/hash change.
    let store_always = Arc::new(Mutex::new(MemoryPermissionStore::new()));
    let mut host_a1 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store_always));
    host_a1
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host_a1.set_permission_handler(|_| PermissionGrant::Always);
    let mut vm_a1 = Vm::load_with_host(&prog, Box::new(host_a1)).unwrap();
    assert_eq!(vm_a1.run(), ExecState::Halted);
    assert_eq!(resp(&vm_a1, 2000), (0, 3, 0));

    let mut host_a2 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store_always));
    host_a2
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host_a2.set_session_in_use(false);
    host_a2.set_permission_handler(|_| panic!("Always grant must allow even in background"));
    let mut vm_a2 = Vm::load_with_host(&prog, Box::new(host_a2)).unwrap();
    assert_eq!(vm_a2.run(), ExecState::Halted);
    assert_eq!(resp(&vm_a2, 2000), (0, 3, 0));

    // Recompile with a trivial data change -> new content_hash -> old Always grant invalidated!
    let mut prog_v2 = prog.clone();
    prog_v2.segments[1].data[0] = 1;
    prog_v2.finalize_hash().unwrap();
    let mut host_a3 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store_always));
    host_a3
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host_a3.set_permission_handler(|_| PermissionGrant::Deny);
    let mut vm_a3 = Vm::load_with_host(&prog_v2, Box::new(host_a3)).unwrap();
    assert_eq!(vm_a3.run(), ExecState::Halted);
    assert_eq!(resp(&vm_a3, 2000), (SysError::Eacces.code(), 0, 0));

    // 4. Sandbox mode: blocks even declared permissions with 0 prompts.
    let mut host_sb = MemoryHost::new();
    host_sb
        .insert_manifest_file("assets/logo.png", b"PNG")
        .unwrap();
    host_sb.set_sandbox_only(true);
    host_sb.set_permission_handler(|_| panic!("sandbox mode must never prompt"));
    let mut vm_sb = Vm::load_with_host(&prog, Box::new(host_sb)).unwrap();
    assert_eq!(vm_sb.run(), ExecState::Halted);
    assert_eq!(resp(&vm_sb, 2000), (SysError::Eacces.code(), 0, 0));

    // Sanity-check OpenFlags constants are unchanged.
    assert_eq!(OpenFlags::O_READ, 1);
}

#[test]
fn waiting_io_cooperative_reader_writer_and_timeouts_in_both_modes() {
    // Two controllers: controller 0 blocks on SYS_READ from empty pipe,
    // controller 1 yields, writes "hi" to write_fd, and halts.
    let src = r#"
.entry 0
.segment code, 0, rx
    SPAWN [child_id], [abs27(writer_ptr)], [0]
    SYSCALL [r_read], [req_read]
    JOIN [join_status], [child_id]
    HALT
.segment child, 1000, x
writer:
    NOP
    NOP
    SYSCALL [r_write], [req_write]
    HALT
.segment data, 2000, rw
r_read: .zero 81
r_write: .zero 81
read_buf: .zero 27
child_id: .word 0
writer_ptr: .word writer
join_status: .trit 0
write_data: .utf8 "hi"
req_read:
    .word 9
    .word 3
    .word read_buf
    .word 2
    .word 0
req_write:
    .word 10
    .word 4
    .word write_data
    .word 2
    .word 0
"#;
    let prog = build(src);

    for mode in MODES {
        let mut host = MemoryHost::new();
        let (rfd, wfd) = host.mount_pipe(true, None);
        assert_eq!((rfd, wfd), (3, 4));
        let mut vm = Vm::load_with_host(&prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(
            vm.run(),
            ExecState::Halted,
            "{mode:?}: {:?}",
            vm.controllers()
        );
        assert!(!vm.any_faulted());
        assert_eq!(vm.syscalls_executed(), 2);
        // r_read at 2000: status=0, r0=2, r1=0
        assert_eq!(resp(&vm, 2000), (0, 2, 0));
        // r_write at 2081: status=0, r0=2, r1=0
        assert_eq!(resp(&vm, 2081), (0, 2, 0));
        // read_buf at 2162: 'h', 'i'
        assert_eq!(
            vm.memory().read_int(2162.into(), Width::W9).unwrap(),
            i64::from(b'h')
        );
        assert_eq!(
            vm.memory().read_int(2171.into(), Width::W9).unwrap(),
            i64::from(b'i')
        );
    }

    // Single controller blocking read with 10ms timeout & 5ms deterministic poll clock step => ETIMEDOUT (-13).
    let timeout_prog = build(
        r#"
.entry 0
.segment code, 0, rx
    SYSCALL [r_read], [req_read]
    HALT
.segment data, 2000, rw
r_read: .zero 81
read_buf: .zero 27
req_read:
    .word 9
    .word 3
    .word read_buf
    .word 2
    .word 0
"#,
    );
    for mode in MODES {
        let mut host = MemoryHost::new();
        let (rfd, _wfd) = host.mount_pipe(true, Some(10));
        assert_eq!(rfd, 3);
        host.set_poll_clock_step_ns(5_000_000);
        let mut vm = Vm::load_with_host(&timeout_prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert!(!vm.any_faulted());
        assert_eq!(vm.syscalls_executed(), 1);
        assert_eq!(resp(&vm, 2000), (SysError::Etimedout.code(), 0, 0));
    }

    // Single controller infinite blocking read with no ready writers => ControllerDeadlock (never hangs).
    for mode in MODES {
        let mut host = MemoryHost::new();
        let (rfd, _wfd) = host.mount_pipe(true, None);
        assert_eq!(rfd, 3);
        let mut vm = Vm::load_with_host(&timeout_prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Faulted);
        assert_eq!(vm.fault().unwrap().kind, FaultKind::ControllerDeadlock);
    }

    // Non-blocking empty pipe => immediate EAGAIN (-12) without parking.
    for mode in MODES {
        let mut host = MemoryHost::new();
        let (rfd, _wfd) = host.mount_pipe(false, None);
        assert_eq!(rfd, 3);
        let mut vm = Vm::load_with_host(&timeout_prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(resp(&vm, 2000), (SysError::Eagain.code(), 0, 0));
    }
}
