use btvm::assembler::assemble_to_bytes;
use btvm::btf::{
    self,
    DecodedFloat::Finite,
    FloatFormat::{Float27, Float54},
};
use btvm::core::{encode_balanced_i64, encode_balanced_int, Trit, H};
use btvm::disassembler::disassemble_bytes;
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, ScheduleMode, Vm};

use ScheduleMode::{BankParallel, RoundRobin};

fn assemble_example(source: &str) -> TefProgram {
    let bytes = assemble_to_bytes(source).unwrap();
    let disassembly = disassemble_bytes(&bytes).unwrap();
    assert_eq!(assemble_to_bytes(&disassembly).unwrap(), bytes);
    TefProgram::from_bytes(&bytes).unwrap()
}

fn run(program: &TefProgram, mode: ScheduleMode, count: usize) -> Vm {
    let mut vm = Vm::load(program).unwrap();
    vm.set_schedule_mode(mode);
    assert_eq!(
        vm.run(),
        ExecState::Halted,
        "{mode:?}: {:?}",
        vm.controllers()
    );
    assert_eq!(vm.controllers().len(), count);
    for (id, controller) in vm.controllers().iter().enumerate() {
        assert_eq!(controller.id(), id as i64);
        assert_eq!(controller.exec_state().to_trit(), 0, "{controller:?}");
        assert_eq!(controller.fault(), None, "{controller:?}");
    }
    vm
}

fn trits(vm: &Vm, address: i64, expected: &[Trit]) {
    assert_eq!(
        vm.inspect_memory(address.into(), expected.len()).unwrap(),
        expected,
        "memory at {address}"
    );
}

fn ints(vm: &Vm, address: i64, width: usize, expected: &[i64]) {
    let encoded: Vec<_> = expected
        .iter()
        .flat_map(|&val| encode_balanced_i64(val, width).unwrap())
        .collect();
    trits(vm, address, &encoded);
}

#[test]
fn bigint_81t() {
    let program = assemble_example(include_str!("../examples/bigint_81t.tasm"));
    let vm = run(&program, RoundRobin, 1);
    ints(&vm, 2000, 27, &[-H, -H, 8]);
    ints(&vm, 2081, 27, &[H, H, 5]);
    trits(
        &vm,
        2162,
        &encode_balanced_int(i128::from(H).pow(2), 54).unwrap(),
    );
    trits(&vm, 2216, &[1, 1, 0, -1, -1, 0]);
}

#[test]
fn lut3_full_adder() {
    let program = assemble_example(include_str!("../examples/lut3_full_adder.tasm"));
    let vm = run(&program, RoundRobin, 1);
    let (mut sum, mut carry) = (Vec::new(), Vec::new());
    for a in -1..=1 {
        for b in -1..=1 {
            for cin in [1, 0, -1] {
                let total: Trit = a + b + cin;
                let cout = (total + 1).div_euclid(3);
                sum.push(total - 3 * cout);
                carry.push(cout);
            }
        }
    }
    trits(&vm, 2000, &sum);
    trits(&vm, 2027, &carry);
}

#[test]
fn float54_newton_sqrt() {
    let program = assemble_example(include_str!("../examples/float54_newton_sqrt.tasm"));
    let vm = run(&program, RoundRobin, 1);
    // The correctly rounded mantissas of sqrt(2) * 3^44 and sqrt(2) * 3^20.
    const SQRT_2_M54: u128 = 1_392_676_365_698_451_567_485;
    const SQRT_2_M27: u128 = 4_931_057_789;
    let sqrt_2 = |mag| Finite {
        sign: 1,
        mag,
        exp: 0,
    };
    trits(&vm, 2000, &btf::encode54(sqrt_2(SQRT_2_M54 - 1)));
    trits(&vm, 2216, &btf::encode54(sqrt_2(SQRT_2_M54)));
    trits(&vm, 2452, &btf::encode27(sqrt_2(SQRT_2_M27)));
    for (lane, root) in [(1, 2), (2, 3), (3, 5)] {
        let wide = btf::encode54(btf::itof(root, Float54));
        let narrow = btf::encode27(btf::itof(root, Float27));
        trits(&vm, 2000 + 54 * lane, &wide);
        trits(&vm, 2216 + 54 * lane, &wide);
        trits(&vm, 2452 + 27 * lane, &narrow);
    }
    trits(&vm, 2432, &[-1, 0, 0, 0, 1, 1, 1, 1]);
    ints(&vm, 2440, 3, &[2, 2, 2, 2]);
    ints(&vm, 2560, 27, &[1, 2, 3, 5]);
}

#[test]
fn cas_work_queue() {
    let program = assemble_example(include_str!("../examples/cas_work_queue.tasm"));
    let squares: Vec<_> = (1..=12).map(|i| i * i).collect();
    for mode in [RoundRobin, BankParallel] {
        let vm = run(&program, mode, 5);
        ints(&vm, 2000, 27, &[12, squares.iter().sum(), 1, 2, 3, 4]);
        trits(&vm, 2162, &[0; 4]);
        ints(&vm, 2166, 27, &squares);
        for id in 1..=4 {
            ints(&vm, id * 20_000, 27, &[id]);
        }
    }
}

#[test]
fn ternary_nn_parallel() {
    let program = assemble_example(include_str!("../examples/ternary_nn_parallel.tasm"));
    let serial = run(&program, RoundRobin, 5);
    let parallel = run(&program, BankParallel, 5);
    assert!(parallel.max_parallel_batch_size() >= 2);
    for vm in [&serial, &parallel] {
        for (lane, (dot, numerator)) in [(-11, -5), (10, 7), (0, 9), (-11, -8)]
            .into_iter()
            .enumerate()
        {
            let bank_slot = (lane as i64 + 1) * 20_000;
            ints(vm, bank_slot + 33, 27, &[dot]);
            let activation = btf::fdiv(
                btf::itof(numerator, Float54),
                btf::itof(3, Float54),
                Float54,
            );
            let expected = btf::encode54(activation);
            trits(vm, bank_slot + 60, &expected);
            trits(vm, 2000 + 54 * lane as i64, &expected);
        }
        trits(vm, 2216, &[0; 4]);
        ints(vm, 2220, 27, &[1, 2, 3, 4]);
    }
    for segment in &program.segments {
        let address = segment.address.into();
        let len = segment.memory_size as usize;
        assert_eq!(
            serial.inspect_memory(address, len).unwrap(),
            parallel.inspect_memory(address, len).unwrap(),
            "mapped segment at {address}"
        );
    }
}

#[test]
fn ati_recursive_parallel() {
    let program = assemble_example(include_str!("../examples/ati_recursive_parallel.tasm"));
    for mode in [RoundRobin, BankParallel] {
        let vm = run(&program, mode, 3);
        trits(&vm, 6108, &[0, 0]);
        for (id, root, n) in [(1, 24096, 24), (2, 44096, 18)] {
            assert_eq!(vm.controller(id).unwrap().fp(), root);
            ints(&vm, root, 27, &[-H, -H, n * (n + 1) / 2, n]);
        }
    }
}

#[test]
fn p2_sandbox_io() {
    use btvm::host::MemoryHost;

    let program = assemble_example(include_str!("../examples/p2_sandbox_io.tasm"));
    for mode in [RoundRobin, BankParallel] {
        let mut host = MemoryHost::new();
        let dir = host.mount_dir(false);
        assert_eq!(dir, 0);
        host.set_args(vec!["ternary".into()]);
        let mut vm = Vm::load_with_host(&program, Box::new(host)).unwrap();
        vm.set_schedule_mode(mode);
        assert_eq!(vm.run(), ExecState::Halted);
        assert_eq!(vm.exit_code(), Some(0));
        assert!(!vm.any_faulted());
        // Verify stat_sz == 13 ("BTVM:ternary\n"), trit_read_cnt == 15, trit_out matches payload.
        ints(&vm, 10324, 27, &[13, 15]);
        trits(
            &vm,
            10378,
            &[1, -1, 0, 1, -1, 0, 0, 1, 1, -1, -1, -1, 1, 1, 0],
        );
        ints(&vm, 10393, 27, &[1, 7]);
    }
}
