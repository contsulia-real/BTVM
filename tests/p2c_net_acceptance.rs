//! P2-C acceptance tests: SYS_NET_* (36..=44), MemoryNet, WaitingIo, permissions, and StdHost loopback.

use std::sync::{Arc, Mutex};

use btvm::core::{self, Width};
use btvm::host::{MemoryHost, SysError};
use btvm::net::{POLL_ERR, POLL_READ, POLL_WRITE};
use btvm::perm::{MemoryPermissionStore, PermissionGrant};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};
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

fn read_w9_string(vm: &Vm, addr: i64, len: i64) -> String {
    let mut bytes = Vec::with_capacity(len.max(0) as usize);
    for i in 0..len.max(0) {
        let v = vm
            .memory()
            .read_int((addr + i * 9).into(), Width::W9)
            .unwrap();
        bytes.push(v as u8);
    }
    String::from_utf8(bytes).unwrap()
}

#[test]
fn memory_net_tcp_multi_controller_echo_half_close_and_trit_mode() {
    let src = r#"
.meta "net_echo", "0.1.0"
.perm "net:local"
.entry 0
.segment code, 0, rx
    SYSCALL [r_listen], [req_listen]
    SPAWN [child_id], [abs27(client_ptr)], [0]
    COPY [req_accept+27], [r_listen+27], 27
    SYSCALL [r_accept], [req_accept]
    COPY [req_srv_read+27], [r_accept+27], 27
    SYSCALL [r_srv_read], [req_srv_read]
    COPY [req_srv_write+27], [r_accept+27], 27
    SYSCALL [r_srv_write], [req_srv_write]
    COPY [req_srv_trit_read+27], [r_accept+27], 27
    SYSCALL [r_srv_trit_read], [req_srv_trit_read]
    COPY [req_srv_eof+27], [r_accept+27], 27
    SYSCALL [r_srv_eof], [req_srv_eof]
    COPY [req_srv_close+27], [r_accept+27], 27
    SYSCALL [r_srv_close], [req_srv_close]
    COPY [req_lst_close+27], [r_listen+27], 27
    SYSCALL [r_lst_close], [req_lst_close]
    JOIN [join_status], [child_id]
    HALT
.segment child, 10000, x
client:
    SYSCALL [r_connect], [req_connect]
    COPY [req_cli_laddr+27], [r_connect+27], 27
    SYSCALL [r_cli_laddr], [req_cli_laddr]
    COPY [req_cli_paddr+27], [r_connect+27], 27
    SYSCALL [r_cli_paddr], [req_cli_paddr]
    COPY [req_cli_nodelay+27], [r_connect+27], 27
    SYSCALL [r_cli_nodelay], [req_cli_nodelay]
    COPY [req_cli_write+27], [r_connect+27], 27
    SYSCALL [r_cli_write], [req_cli_write]
    COPY [req_cli_read+27], [r_connect+27], 27
    SYSCALL [r_cli_read], [req_cli_read]
    COPY [req_cli_trit_write+27], [r_connect+27], 27
    SYSCALL [r_cli_trit_write], [req_cli_trit_write]
    COPY [req_cli_shut+27], [r_connect+27], 27
    SYSCALL [r_cli_shut], [req_cli_shut]
    COPY [req_cli_close+27], [r_connect+27], 27
    SYSCALL [r_cli_close], [req_cli_close]
    HALT
.segment data, 20000, rw
r_listen: .zero 81
r_accept: .zero 81
r_srv_read: .zero 81
r_srv_write: .zero 81
r_srv_trit_read: .zero 81
r_srv_eof: .zero 81
r_srv_close: .zero 81
r_lst_close: .zero 81
r_connect: .zero 81
r_cli_laddr: .zero 81
r_cli_paddr: .zero 81
r_cli_nodelay: .zero 81
r_cli_write: .zero 81
r_cli_read: .zero 81
r_cli_trit_write: .zero 81
r_cli_shut: .zero 81
r_cli_close: .zero 81
child_id: .word 0
join_status: .trit 0
client_ptr: .word client
addr_str: .utf8 "127.0.0.1:18081"
peer_buf: .zero 576
laddr_buf: .zero 576
paddr_buf: .zero 576
srv_rx_buf: .zero 180
cli_rx_buf: .zero 180
tx_msg: .utf8 "ping"
echo_msg: .utf8 "pong"
tx_trits:
    .trit +1
    .trit -1
    .trit 0
    .trit +1
    .trit -1
    .trit 0
    .trit +1
    .trit -1
    .trit +1
    .trit 0
srv_rx_trits: .zero 10
req_listen:
    .word 36
    .word addr_str
    .word 15
    .word 16
    .word 0
req_accept:
    .word 37
    .word 0
    .word peer_buf
    .word 64
    .word -1
req_srv_read:
    .word 9
    .word 0
    .word srv_rx_buf
    .word 4
    .word 0
req_srv_write:
    .word 10
    .word 0
    .word echo_msg
    .word 4
    .word 0
req_srv_trit_read:
    .word 9
    .word 0
    .word srv_rx_trits
    .word 10
    .word 1
req_srv_eof:
    .word 9
    .word 0
    .word srv_rx_buf
    .word 4
    .word 0
req_srv_close:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
req_lst_close:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
req_connect:
    .word 38
    .word addr_str
    .word 15
    .word -1
    .word 0
req_cli_laddr:
    .word 42
    .word 0
    .word 5
    .word laddr_buf
    .word 64
req_cli_paddr:
    .word 42
    .word 0
    .word 6
    .word paddr_buf
    .word 64
req_cli_nodelay:
    .word 42
    .word 0
    .word 4
    .word 1
    .word 0
req_cli_write:
    .word 10
    .word 0
    .word tx_msg
    .word 4
    .word 0
req_cli_read:
    .word 9
    .word 0
    .word cli_rx_buf
    .word 4
    .word 0
req_cli_trit_write:
    .word 10
    .word 0
    .word tx_trits
    .word 10
    .word 1
req_cli_shut:
    .word 42
    .word 0
    .word 0
    .word 1
    .word 0
req_cli_close:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
"#;
    let mut prog = build(src);
    prog.finalize_hash().unwrap();

    for mode in MODES {
        let mut host = MemoryHost::new();
        host.set_permission_handler(|_| PermissionGrant::Once);
        let mut vm = Vm::load_with_host(&prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted, "{mode:?}");
        assert!(!vm.any_faulted());

        assert_eq!(resp(&vm, 20000).0, 0);
        assert_eq!(resp(&vm, 20000).2, 18081);
        assert_eq!(resp(&vm, 20081).0, 0);
        let peer_len = resp(&vm, 20081).2;
        assert!(peer_len > 0);
        assert_eq!(resp(&vm, 20162), (0, 4, 0));
        assert_eq!(resp(&vm, 20243), (0, 4, 0));
        assert_eq!(resp(&vm, 20324), (0, 10, 0));
        assert_eq!(resp(&vm, 20405), (0, 0, 0));
        assert_eq!(resp(&vm, 20486), (0, 0, 0));
        assert_eq!(resp(&vm, 20567), (0, 0, 0));
        assert_eq!(resp(&vm, 20648).0, 0);
        let paddr_len = resp(&vm, 20810).2;
        assert!(paddr_len > 0);
        assert_eq!(resp(&vm, 20891), (0, 0, 0));
        assert_eq!(resp(&vm, 20972), (0, 4, 0));
        assert_eq!(resp(&vm, 21053), (0, 4, 0));
        assert_eq!(resp(&vm, 21134), (0, 10, 0));
        assert_eq!(resp(&vm, 21215), (0, 0, 0));
        assert_eq!(resp(&vm, 21296), (0, 0, 0));

        // Layout check from data segment:
        let peer_buf_addr = 20000 + 17 * 81 + 27 + 1 + 27 + 15 * 9;
        let srv_rx_addr = peer_buf_addr + 3 * 576;
        let cli_rx_addr = srv_rx_addr + 180;
        assert_eq!(read_w9_string(&vm, srv_rx_addr, 4), "ping");
        assert_eq!(read_w9_string(&vm, cli_rx_addr, 4), "pong");
        let srv_trits_addr = cli_rx_addr + 180 + 4 * 9 + 4 * 9 + 10;
        let expected = [1, -1, 0, 1, -1, 0, 1, -1, 1, 0];
        for (i, &exp) in expected.iter().enumerate() {
            assert_eq!(
                vm.memory()
                    .read_trit((srv_trits_addr + i as i64).into())
                    .unwrap(),
                exp
            );
        }
        let peer_addr_str = read_w9_string(&vm, peer_buf_addr, peer_len);
        assert!(peer_addr_str.starts_with("127.0.0.1:"));
    }
}

#[test]
fn memory_net_udp_poll_resolve_timeouts_and_invalid_trit_frame() {
    let src = r#"
.meta "net_udp_poll", "0.1.0"
.perm "net:all"
.entry 0
.segment code, 0, rx
    SYSCALL [r_res_ok], [req_res_ok]
    SYSCALL [r_res_bad], [req_res_bad]
    SYSCALL [r_udp1], [req_udp1]
    SYSCALL [r_udp2], [req_udp2]
    SYSCALL [r_send1], [req_send1]
    COPY [poll_arr], [r_udp2+27], 27
    SYSCALL [r_poll], [req_poll]
    COPY [req_recv2+27], [r_udp2+27], 27
    SYSCALL [r_recv2], [req_recv2]
    COPY [req_send_t+27], [r_udp2+27], 27
    SYSCALL [r_send_t], [req_send_t]
    COPY [req_recv_t+27], [r_udp2+27], 27
    SYSCALL [r_recv_t], [req_recv_t]
    SYSCALL [r_poll_to], [req_poll_to]
    SYSCALL [r_poll_nb], [req_poll_nb]
    HALT
.segment data, 2000, rw
r_res_ok: .zero 81
r_res_bad: .zero 81
r_udp1: .zero 81
r_udp2: .zero 81
r_send1: .zero 81
r_poll: .zero 81
r_recv2: .zero 81
r_send_t: .zero 81
r_recv_t: .zero 81
r_poll_to: .zero 81
r_poll_nb: .zero 81
host_ok: .utf8 "api.btvm.test"
host_bad: .utf8 "missing.invalid"
res_buf: .zero 576
addr_ephem: .utf8 "127.0.0.1:0"
addr_u2: .utf8 "127.0.0.1:19002"
payload: .utf8 "hello-udp"
peer_out: .zero 576
data_out: .zero 576
trit_tx:
    .trit -1
    .trit 0
    .trit +1
    .trit +1
    .trit 0
trit_rx: .zero 5
send_desc:
    .word addr_u2
    .word 15
    .word payload
    .word 9
recv_desc:
    .word peer_out
    .word 64
    .word data_out
    .word 64
    .word 0
    .word 0
send_t_desc:
    .word addr_u2
    .word 15
    .word trit_tx
    .word 5
recv_t_desc:
    .word peer_out
    .word 64
    .word trit_rx
    .word 5
    .word 0
    .word 0
poll_arr:
    .word 0
    .word 1
    .word 0
req_res_ok:
    .word 44
    .word host_ok
    .word 13
    .word res_buf
    .word 64
req_res_bad:
    .word 44
    .word host_bad
    .word 15
    .word res_buf
    .word 64
req_udp1:
    .word 39
    .word addr_ephem
    .word 11
    .word 0
    .word 0
req_udp2:
    .word 39
    .word addr_u2
    .word 15
    .word 0
    .word 0
req_send1:
    .word 40
    .word 3
    .word send_desc
    .word 0
    .word 0
req_poll:
    .word 43
    .word poll_arr
    .word 1
    .word 0
    .word 0
req_recv2:
    .word 41
    .word 0
    .word recv_desc
    .word 0
    .word 0
req_send_t:
    .word 40
    .word 0
    .word send_t_desc
    .word 1
    .word 0
req_recv_t:
    .word 41
    .word 0
    .word recv_t_desc
    .word 1
    .word 0
req_poll_to:
    .word 43
    .word poll_arr
    .word 1
    .word 10
    .word 0
req_poll_nb:
    .word 43
    .word poll_arr
    .word 1
    .word 0
    .word 0
"#;
    let mut prog = build(src);
    prog.finalize_hash().unwrap();

    for mode in MODES {
        let mut host = MemoryHost::new();
        host.add_dns_record("api.btvm.test", vec!["127.0.0.1".into()]);
        host.set_poll_clock_step_ns(5_000_000);
        host.set_permission_handler(|_| PermissionGrant::Once);
        let mut vm = Vm::load_with_host(&prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert!(!vm.any_faulted());

        assert_eq!(resp(&vm, 2000), (0, 9, 9));
        assert_eq!(resp(&vm, 2081), (SysError::Enoent.code(), 0, 0));
        assert_eq!(resp(&vm, 2162).0, 0);
        assert!(resp(&vm, 2162).2 >= 49_152);
        assert_eq!(resp(&vm, 2243), (0, 4, 19002));
        assert_eq!(resp(&vm, 2324), (0, 9, 0));
        assert_eq!(resp(&vm, 2405), (0, 1, 0));
        assert_eq!(resp(&vm, 2486).0, 0);
        assert_eq!(resp(&vm, 2486).1, 9);
        assert_eq!(resp(&vm, 2567), (0, 5, 0));
        assert_eq!(resp(&vm, 2648).0, 0);
        assert_eq!(resp(&vm, 2648).1, 5);
        assert_eq!(resp(&vm, 2729), (SysError::Etimedout.code(), 0, 0));
        assert_eq!(resp(&vm, 2810), (0, 0, 0));
    }

    // Invalid 5T compressed byte (250 >= 243) on UDP IO_MODE_TRIT returns EIO without polluting buffer.
    let bad_trit_src = r#"
.meta "bad_trit_udp", "0.1.0"
.perm "net:local"
.entry 0
.segment code, 0, rx
    SYSCALL [r_bind], [req_bind]
    COPY [req_send+27], [r_bind+27], 27
    SYSCALL [r_send], [req_send]
    COPY [req_recv+27], [r_bind+27], 27
    SYSCALL [r_recv], [req_recv]
    HALT
.segment data, 2000, rw
r_bind: .zero 81
r_send: .zero 81
r_recv: .zero 81
addr: .utf8 "127.0.0.1:19055"
bad_byte: .tryte 250
peer_out: .zero 270
trit_out:
    .trit +1
    .trit +1
    .trit +1
    .trit +1
    .trit +1
send_desc:
    .word addr
    .word 15
    .word bad_byte
    .word 1
recv_desc:
    .word peer_out
    .word 30
    .word trit_out
    .word 5
    .word 0
    .word 0
req_bind:
    .word 39
    .word addr
    .word 15
    .word 0
    .word 0
req_send:
    .word 40
    .word 0
    .word send_desc
    .word 0
    .word 0
req_recv:
    .word 41
    .word 0
    .word recv_desc
    .word 1
    .word 0
"#;
    let mut bad_prog = build(bad_trit_src);
    bad_prog.finalize_hash().unwrap();
    let mut host = MemoryHost::new();
    host.set_permission_handler(|_| PermissionGrant::Once);
    let mut vm = Vm::load_with_host(&bad_prog, Box::new(host)).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(resp(&vm, 2162), (SysError::Eio.code(), 0, 0));
    let trit_out_addr = 2000 + 3 * 81 + 15 * 9 + 9 + 270;
    for i in 0..5 {
        assert_eq!(
            vm.memory().read_trit((trit_out_addr + i).into()).unwrap(),
            1
        );
    }
    assert!(core::unpack_5trits(250).is_err());
}

#[test]
fn net_permissions_four_level_and_memory_validation() {
    let src = r#"
.meta "net_perm", "0.1.0"
.perm "net:connect:127.0.0.1:8080"
.perm "net:listen:127.0.0.1:8080"
.entry 0
.segment code, 0, rx
    SYSCALL [r_listen], [req_listen]
    SYSCALL [r_bad_conn], [req_bad_conn]
    SYSCALL [r_ok_conn], [req_ok_conn]
    HALT
.segment data, 2000, rw
r_listen: .zero 81
r_bad_conn: .zero 81
r_ok_conn: .zero 81
ok_addr: .utf8 "127.0.0.1:8080"
bad_addr: .utf8 "9.9.9.9:53"
req_listen:
    .word 36
    .word ok_addr
    .word 14
    .word 16
    .word 0
req_bad_conn:
    .word 38
    .word bad_addr
    .word 10
    .word 0
    .word 0
req_ok_conn:
    .word 38
    .word ok_addr
    .word 14
    .word 0
    .word 0
"#;
    let mut prog = build(src);
    prog.finalize_hash().unwrap();

    let store = Arc::new(Mutex::new(MemoryPermissionStore::new()));
    let mut host1 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    host1.set_permission_handler(|req| {
        assert!(
            req.display_scope() == "net:listen 127.0.0.1:8080"
                || req.display_scope() == "net:connect 127.0.0.1:8080",
            "unexpected prompt scope: {}",
            req.display_scope()
        );
        PermissionGrant::WhileInUse
    });
    let mut vm1 = Vm::load_with_host(&prog, Box::new(host1)).unwrap();
    assert_eq!(vm1.run(), ExecState::Halted);
    assert_eq!(resp(&vm1, 2000).0, 0);
    assert_eq!(resp(&vm1, 2081), (SysError::Eacces.code(), 0, 0));
    assert_eq!(resp(&vm1, 2162).0, 0);

    let mut host2 = MemoryHost::new().with_shared_perm_store(Arc::clone(&store));
    host2.set_session_in_use(false);
    host2.set_permission_handler(|_| panic!("WhileInUse background deny must not prompt"));
    let mut vm2 = Vm::load_with_host(&prog, Box::new(host2)).unwrap();
    assert_eq!(vm2.run(), ExecState::Halted);
    assert_eq!(resp(&vm2, 2000), (SysError::Eacces.code(), 0, 0));

    let mem_check_src = r#"
.meta "net_mem", "0.1.0"
.perm "net:all"
.entry 0
.segment code, 0, rx
    SYSCALL [r_ov], [req_ov]
    SYSCALL [r_ro], [req_ro]
    HALT
.segment rodata, 1500, r
ro_buf: .zero 90
.segment data, 2000, rw
r_ov: .zero 81
r_ro: .zero 81
host_s: .utf8 "localhost"
req_ov:
    .word 44
    .word host_s
    .word 9
    .word r_ov
    .word 10
req_ro:
    .word 44
    .word host_s
    .word 9
    .word ro_buf
    .word 10
"#;
    let mut mem_prog = build(mem_check_src);
    mem_prog.finalize_hash().unwrap();
    let mut host3 = MemoryHost::new();
    host3.allow_net_rules(vec!["net:all".into()]).unwrap();
    let mut vm3 = Vm::load_with_host(&mem_prog, Box::new(host3)).unwrap();
    assert_eq!(vm3.run(), ExecState::Halted);
    assert_eq!(resp(&vm3, 2000), (SysError::Einval.code(), 0, 0));
    assert_eq!(resp(&vm3, 2081), (SysError::Efault.code(), 0, 0));
    let _ = (POLL_READ, POLL_WRITE, POLL_ERR);
}

#[cfg(feature = "std-host")]
#[test]
fn std_host_real_loopback_tcp_udp_poll_resolve_and_cli() {
    use std::io;
    use std::time::{SystemTime, UNIX_EPOCH};

    use btvm::cli::run_args;
    use btvm::host::StdHost;
    use btvm::perm::PermissionManifest;

    let src = r#"
.meta "std_loopback", "0.1.0"
.perm "net:local"
.entry 0
.segment code, 0, rx
    SYSCALL [r_listen], [req_listen]
    COPY [req_laddr+27], [r_listen+27], 27
    SYSCALL [r_laddr], [req_laddr]
    COPY [req_connect+54], [r_laddr+54], 27
    SPAWN [child_id], [abs27(client_ptr)], [0]
    COPY [req_accept+27], [r_listen+27], 27
    SYSCALL [r_accept], [req_accept]
    COPY [poll_arr], [r_accept+27], 27
    SYSCALL [r_poll], [req_poll]
    COPY [req_srv_read+27], [r_accept+27], 27
    SYSCALL [r_srv_read], [req_srv_read]
    COPY [req_srv_write+27], [r_accept+27], 27
    SYSCALL [r_srv_write], [req_srv_write]
    COPY [req_srv_close+27], [r_accept+27], 27
    SYSCALL [r_srv_close], [req_srv_close]
    COPY [req_lst_close+27], [r_listen+27], 27
    SYSCALL [r_lst_close], [req_lst_close]
    SYSCALL [r_resolve], [req_resolve]
    SYSCALL [r_ubind], [req_ubind]
    COPY [req_uladdr+27], [r_ubind+27], 27
    SYSCALL [r_uladdr], [req_uladdr]
    COPY [udp_send_desc+27], [r_uladdr+54], 27
    COPY [req_usend+27], [r_ubind+27], 27
    SYSCALL [r_usend], [req_usend]
    COPY [req_urecv+27], [r_ubind+27], 27
    SYSCALL [r_urecv], [req_urecv]
    COPY [req_uclose+27], [r_ubind+27], 27
    SYSCALL [r_uclose], [req_uclose]
    JOIN [join_status], [child_id]
    HALT
.segment child, 10000, x
client:
    SYSCALL [r_connect], [req_connect]
    COPY [req_cli_write+27], [r_connect+27], 27
    SYSCALL [r_cli_write], [req_cli_write]
    COPY [req_cli_read+27], [r_connect+27], 27
    SYSCALL [r_cli_read], [req_cli_read]
    COPY [req_cli_close+27], [r_connect+27], 27
    SYSCALL [r_cli_close], [req_cli_close]
    HALT
.segment data, 20000, rw
r_listen: .zero 81
r_laddr: .zero 81
r_accept: .zero 81
r_poll: .zero 81
r_srv_read: .zero 81
r_srv_write: .zero 81
r_srv_close: .zero 81
r_lst_close: .zero 81
r_resolve: .zero 81
r_ubind: .zero 81
r_uladdr: .zero 81
r_usend: .zero 81
r_urecv: .zero 81
r_uclose: .zero 81
r_connect: .zero 81
r_cli_write: .zero 81
r_cli_read: .zero 81
r_cli_close: .zero 81
child_id: .word 0
join_status: .trit 0
client_ptr: .word client
bind_addr: .utf8 "127.0.0.1:0"
conn_addr_buf: .zero 576
peer_buf: .zero 576
srv_rx_buf: .zero 180
cli_rx_buf: .zero 180
tx_msg: .utf8 "hi"
echo_msg: .utf8 "ok"
host_lh: .utf8 "localhost"
res_buf: .zero 576
uaddr_buf: .zero 576
u_tx: .utf8 "u1"
u_rx: .zero 90
u_peer: .zero 576
poll_arr:
    .word 0
    .word 1
    .word 0
udp_send_desc:
    .word uaddr_buf
    .word 0
    .word u_tx
    .word 2
udp_recv_desc:
    .word u_peer
    .word 64
    .word u_rx
    .word 10
    .word 0
    .word 0
req_listen:
    .word 36
    .word bind_addr
    .word 11
    .word 16
    .word 0
req_laddr:
    .word 42
    .word 0
    .word 5
    .word conn_addr_buf
    .word 64
req_accept:
    .word 37
    .word 0
    .word peer_buf
    .word 64
    .word 5000
req_poll:
    .word 43
    .word poll_arr
    .word 1
    .word 5000
    .word 0
req_srv_read:
    .word 9
    .word 0
    .word srv_rx_buf
    .word 2
    .word 0
req_srv_write:
    .word 10
    .word 0
    .word echo_msg
    .word 2
    .word 0
req_srv_close:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
req_lst_close:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
req_resolve:
    .word 44
    .word host_lh
    .word 9
    .word res_buf
    .word 64
req_ubind:
    .word 39
    .word bind_addr
    .word 11
    .word 0
    .word 0
req_uladdr:
    .word 42
    .word 0
    .word 5
    .word uaddr_buf
    .word 64
req_usend:
    .word 40
    .word 0
    .word udp_send_desc
    .word 0
    .word 0
req_urecv:
    .word 41
    .word 0
    .word udp_recv_desc
    .word 0
    .word 5000
req_uclose:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
req_connect:
    .word 38
    .word conn_addr_buf
    .word 0
    .word 5000
    .word 0
req_cli_write:
    .word 10
    .word 0
    .word tx_msg
    .word 2
    .word 0
req_cli_read:
    .word 9
    .word 0
    .word cli_rx_buf
    .word 2
    .word 0
req_cli_close:
    .word 12
    .word 0
    .word 0
    .word 0
    .word 0
"#;
    let mut prog = build(src);
    prog.finalize_hash().unwrap();

    for mode in MODES {
        let host = StdHost::new(
            Box::new(io::empty()),
            Box::new(io::sink()),
            Box::new(io::sink()),
            Vec::new(),
            Vec::new(),
        )
        .with_sandbox_only(true)
        .with_cli_net_permissions(PermissionManifest::new(vec!["net:local".into()]).unwrap());
        let mut vm = Vm::load_with_host(&prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted, "{mode:?}");
        assert!(!vm.any_faulted());
        for idx in 0..18 {
            assert_eq!(
                resp(&vm, 20000 + idx * 81).0,
                0,
                "syscall #{idx} failed in {mode:?}: {:?}",
                resp(&vm, 20000 + idx * 81)
            );
        }
        let res_len = resp(&vm, 20000 + 8 * 81).1;
        assert!(res_len > 0);
        assert_eq!(resp(&vm, 20000 + 12 * 81).1, 2);
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let tef_path = std::env::temp_dir().join(format!("btvm_p2c_cli_{nanos}.tef"));
    std::fs::write(&tef_path, prog.to_bytes().unwrap()).unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_args(
        [
            "run",
            tef_path.to_str().unwrap(),
            "--sandbox",
            "--net",
            "local",
        ],
        &mut out,
        &mut err,
    );
    let _ = std::fs::remove_file(&tef_path);
    assert_eq!(
        code,
        0,
        "cli failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    );
}

#[cfg(feature = "std-host")]
#[test]
fn std_host_tril_std_net_and_http_loopback() {
    use btvm::host::StdHost;
    use btvm::perm::PermissionManifest;
    use std::io;

    let src = r#"
use std.http.{Server, get, post}
use std.net.{TcpListener, TcpStream, UdpSocket, resolve}
use std.parallel.{JoinOutcome, Scope, Task}

struct HttpClient : Task {
    val base_url: string
    func run(var self) -> i27 {
        match get("${self.base_url}/ping") {
            Ok(resp) -> {
                if resp.status != 200 or resp.body != "pong" {
                    return 10
                }
            }
            Err(_e) -> return 11
        }
        match post("${self.base_url}/echo", "hello-os") {
            Ok(resp) -> {
                if resp.status != 200 or resp.body != "hello-os" {
                    return 12
                }
            }
            Err(_e) -> return 13
        }
        return 0
    }
}

func main() -> Result<i27, Error> {
    val ips = resolve("localhost")?
    if ips.len() == 0 {
        return Ok(1)
    }
    var srv = Server.bind("127.0.0.1:0")?
    val base = "http://${srv.local_addr()?}"
    var task = HttpClient { base_url: base }
    var sc = Scope.new()
    sc.spawn(task as var Task)?

    var (req1, mut_w1) = srv.accept_timeout(5000)?
    if req1.method != "GET" or req1.path != "/ping" {
        return Ok(2)
    }
    mut_w1.respond(200, "text/plain", "pong")?

    var (req2, mut_w2) = srv.accept_timeout(5000)?
    if req2.method != "POST" or req2.path != "/echo" {
        return Ok(3)
    }
    mut_w2.respond(200, "text/plain", req2.body)?
    srv.close()?
    val outcomes = sc.join_all()?
    match outcomes[0] {
        JoinOutcome.Completed(code) -> {
            if code != 0 {
                return Ok(4)
            }
        }
        JoinOutcome.Faulted -> return Ok(4)
    }

    var u1 = UdpSocket.bind("127.0.0.1:0")?
    var u2 = UdpSocket.bind("127.0.0.1:0")?
    val _s = u1.send_str_to(u2.local_addr()?, "udp-ok")?
    val (bytes, _p) = u2.recv_from(64, 5000)?
    if bytes.len() != 6 {
        return Ok(5)
    }
    return Ok(0)
}
"#;
    let prog = tril::compile_to_tef(src).expect("compile tril net+http");
    for mode in MODES {
        let host = StdHost::new(
            Box::new(io::empty()),
            Box::new(io::sink()),
            Box::new(io::sink()),
            Vec::new(),
            Vec::new(),
        )
        .with_sandbox_only(true)
        .with_cli_net_permissions(PermissionManifest::new(vec!["net:local".into()]).unwrap());
        let mut vm = Vm::load_with_host(&prog, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted, "{mode:?}: {:?}", vm.fault());
        assert_eq!(vm.exit_code(), Some(0));
    }
}
