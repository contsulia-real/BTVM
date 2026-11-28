#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::ExecState;
use memory_host::execute_with_mem;

#[test]
fn ternary_nn_parallel_example() {
    let src = include_str!("../../../examples/tril/ternary_nn_parallel.tril");
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(
        capture.stdout,
        b"nn dots=26,4,-8,17 act0=6.5 act1=1.0 act2=0.0 act3=4.25\n"
    );
}

#[test]
fn matrix_reduction_example() {
    let src = include_str!("../../../examples/tril/matrix_reduction.tril");
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(capture.stdout, b"v4:sum=19,dot=-3,masked=5\n");
}

#[test]
fn sandbox_wordcount_example() {
    let src = include_str!("../../../examples/tril/sandbox_wordcount.tril");
    let (code, state, capture, _) = execute_with_mem(src, || {
        let mut h = MemoryHost::new();
        h.set_args(vec!["input.txt".into(), "out.txt".into()]);
        let dir = h.mount_dir(false);
        h.insert_file(
            dir,
            "input.txt",
            b"hello balanced ternary\nsecond line\n".to_vec(),
        )
        .unwrap();
        h
    });
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(capture.stdout, b"lines=2 words=5 bytes=35\n");
    assert_eq!(
        capture.written_files["out.txt"],
        b"lines=2 words=5 bytes=35\n"
    );
}
