#![cfg(feature = "gpu")]

use btvm::backend::{BackendConfig, build_vector_backend, resolve_caps};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, Vm};

#[test]
fn auto_vm_startup_and_small_workloads_never_initialize_standalone_gpu() {
    assert!(!btvm_gpu::is_global_initialized());

    let auto = BackendConfig::auto();
    let caps = resolve_caps(auto);
    let backend = build_vector_backend(auto);
    let _name = backend.name();
    assert!(caps.gpu_compiled);
    assert!(
        !btvm_gpu::is_global_initialized(),
        "resolve_caps() and build_vector_backend(Auto) must remain adapter-probe only"
    );

    // Run a non-trivial scalar + small-vector BTVM program under default BackendConfig::auto().
    let src = r#"
.entry 0
.segment code, 0, rx
    FILL.27 [2000], 42, 1
    ADD.27 [3000], [10000], [12000], 64
    HALT
.segment data, 2000, rw
    .reserve 15000
"#;
    let prog = TefProgram::from_bytes(&tasm::assemble_to_bytes(src).unwrap()).unwrap();
    let mut vm = Vm::load(&prog).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert!(
        !btvm_gpu::is_global_initialized(),
        "default Auto Vm with scalar / small-vector game logic must initialize zero standalone GPU devices"
    );
}
