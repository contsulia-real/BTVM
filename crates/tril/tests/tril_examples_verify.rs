#[path = "support/memory_host.rs"]
mod memory_host;

use btvm::host::MemoryHost;
use btvm::vm::ExecState;
use memory_host::execute_with_mem;

fn assert_tasm_roundtrip(src: &str) {
    let tef_bytes = tril::compile_to_tef(src).unwrap().to_bytes().unwrap();
    let disasm = tasm::disassemble_bytes(&tef_bytes).unwrap();
    let reassembled = tasm::assemble_to_bytes(&disasm).unwrap();
    assert_eq!(reassembled, tef_bytes);
}

#[test]
fn string_concat_example() {
    let src = include_str!("../../../examples/tril/string_concat.tril");
    assert_tasm_roundtrip(src);
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(capture.stdout, b"hello world, Jason.\n");
}

#[test]
fn ternary_nn_parallel_example() {
    let src = include_str!("../../../examples/tril/ternary_nn_parallel.tril");
    assert_tasm_roundtrip(src);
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
    assert_tasm_roundtrip(src);
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(capture.stdout, b"v4:sum=19,dot=-3,masked=5\n");
}

#[test]
fn sandbox_wordcount_example() {
    let src = include_str!("../../../examples/tril/sandbox_wordcount.tril");
    assert_tasm_roundtrip(src);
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

#[test]
fn expr_eval_example() {
    let src = include_str!("../../../examples/tril/expr_eval.tril");
    assert_tasm_roundtrip(src);
    let (code, state, capture, _) = execute_with_mem(src, MemoryHost::new);
    assert_eq!(state, ExecState::Halted);
    assert_eq!(code, 0);
    assert_eq!(
        capture.stdout,
        b"a=7(0t+-+) b=34(0t++-+) c=24(0t+0-0) d=-12(0t--0)\n"
    );
}
