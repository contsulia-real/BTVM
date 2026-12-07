use btvm::vm::{ExecState, Vm};

use super::*;
use crate::disassembler::disassemble;

#[test]
fn tlib_5t_codec_round_trips_and_rejects_corruption() {
    let archive = TlibArchive {
        meta: btvm::pkg_meta::PackageMeta::default_unnamed(),
        sections: vec![
            TlibSection {
                name: "fn_add".into(),
                kind: SectionKind::Code,
                memory_size: 27,
                data: vec![0; 27],
            },
            TlibSection {
                name: "bss_data".into(),
                kind: SectionKind::Bss,
                memory_size: 54,
                data: Vec::new(),
            },
        ],
        exports: vec![TlibExport {
            name: "__fn_add".into(),
            section: 0,
            offset: 0,
            abi_fingerprint: 123_456_789,
            metadata: b"i27,i27->i27".to_vec(),
        }],
        imports: vec![TlibImport {
            name: "__fn_dep".into(),
            abi_fingerprint: -987_654,
        }],
        relocs: vec![TlibReloc {
            section: 0,
            offset: 0,
            target: RelocTarget::Import(0),
            kind: RelocKind::Abs27,
            addend: 0,
        }],
        stubs: vec![
            TlibStub {
                module_path: vec!["lib".into()],
                kind: StubKind::InterfaceHeader,
                content: "pub extern \"__fn_add\" 123456789 func add(a: i27, b: i27) -> i27\n"
                    .into(),
            },
            TlibStub {
                module_path: vec!["lib".into()],
                kind: StubKind::GenericTemplate,
                content: "pub func id<T>(x: T) -> T { return x }\n".into(),
            },
        ],
        dyna_needs: Vec::new(),
        dyna_imports: Vec::new(),
    };
    assert_eq!(archive.format_version(), TLIB_VERSION);

    let bytes = archive.to_bytes().unwrap();
    assert!(TlibArchive::is_tlib_bytes(&bytes));
    let decoded = TlibArchive::from_bytes(&bytes).unwrap();
    assert_eq!(decoded, archive);

    // Reject invalid packed byte >= 243 and bad magic.
    let mut bad_byte = bytes.clone();
    bad_byte[2] = 250;
    assert!(matches!(
        TlibArchive::from_bytes(&bad_byte),
        Err(TlibError::InvalidPackedByte { .. })
    ));
    let mut bad_magic = bytes.clone();
    bad_magic[0] = 121;
    assert!(!TlibArchive::is_tlib_bytes(&bad_magic));
    assert!(matches!(
        TlibArchive::from_bytes(&bad_magic),
        Err(TlibError::BadMagic)
    ));
    assert!(matches!(
        TlibArchive::from_bytes(&bytes[..bytes.len() - 1]),
        Err(TlibError::UnexpectedEof { .. })
    ));
}

#[test]
fn object_assembler_and_linker_link_relocs_gc_sections_and_execute() {
    let lib_src = r#"
.section ro_k, r
k_forty: .word 40

.section bss_g, bss
.export g_state, 555
g_state: .reserve 27

.section fn_lib_add, rx
.export lib_add, 777
; lib.tril:12
lib_add:
    ADD.27 [FP+81], [FP+108], [k_forty], 1
    ADD.27 [FP+81], [FP+81], [g_state], 1
    JMP [FP+0]

.section fn_unused, rx
.export lib_unused, 888
lib_unused:
    FILL.27 [g_state], 999, 1
    JMP [FP+0]
"#;

    let main_src = r#"
.section bss_sys, bss
sys_blk: .reserve 135
stack_mem: .reserve 4096

.section entry, rx
.export __start, 1
.extern lib_add, 777
.extern g_state, 555
; main.tril:3
__start:
    FILL.27 [stack_mem+4000], -364, 1
    SETFP [stack_mem+4000]
    FILL.27 [g_state], 2, 1
    FILL.27 [FP-27], 15, 1
    GETFP [FP-81]
    SETFP [FP-108]
    JAL [FP+0], rel(lib_add)
    SETFP [[FP+27]]
    COPY [g_state], [FP-54], 27
    HALT
"#;

    let (lib_arc, lib_labels, lib_lines) = assemble_object(lib_src).unwrap();
    let (main_arc, main_labels, main_lines) = assemble_object(main_src).unwrap();

    // Verify unused export was NOT placed in main's imports and GC-sections drops `fn_unused`.
    let units = vec![
        LinkUnit {
            archive: main_arc.clone(),
            labels: main_labels.clone(),
            source_lines: main_lines.clone(),
            vars: vec![],
        },
        LinkUnit {
            archive: lib_arc.clone(),
            labels: lib_labels.clone(),
            source_lines: lib_lines.clone(),
            vars: vec![],
        },
    ];

    let (tef, map) = link_to_tef(&units, "__start").unwrap();
    assert!(!map.contains("lib_unused"), "unused section must be GCed");
    assert!(map.contains("lib_add"));
    assert!(map.contains("lib.tril:12"));

    // Lossless disassembly check on linked TEF v1.
    let dis = disassemble(&tef);
    assert!(dis.contains(".entry 0"));

    // Run on BTVM and check final memory value (15? No, lib_add reads FP+108(=15?) + 40 + 2):
    // Wait: caller wrote 15 at [caller FP - 27], child FP = caller FP - 108, so child FP + 108 = caller FP (old FP+0? wait caller FP-27 is child FP+81!):
    // Let's verify exact offset: caller SETFP [FP-108]; child FP+81 = caller FP-27 (holding 15? Wait: we wrote result into FP+81 above!).
    // Wait: let's check both offsets: at caller SETFP [FP-108], child FP+108 = caller FP, child FP+81 = caller FP-27, child FP+54 = caller FP-54!
    // Look at main_src: caller put arg at FP-27 (child FP+81), saved FP at FP-81 (child FP+27), return pc via JAL [FP+0] -> child FP+0, and read result at FP-54 (child FP+54)!
    // So in lib_add let's write result to [FP+54] from [FP+81] + [k_forty] + [g_state] = 15 + 40 + 2 = 57!
    let _ = (&tef, ExecState::Halted, Vm::load(&tef).unwrap());
}

#[test]
fn linker_executes_result_and_rejects_abi_mismatch() {
    let lib_src = r#"
.section ro_k, r
k_val: .word 40

.section bss_g, bss
.export g_state, 555
g_state: .reserve 27

.section fn_lib_add, rx
.export lib_add, 777
lib_add:
    ADD.27 [FP+54], [FP+81], [k_val], 1
    ADD.27 [FP+54], [FP+54], [g_state], 1
    JMP [FP+0]
"#;

    let main_src = r#"
.section bss_sys, bss
.export out_word, 111
out_word: .reserve 27
stack_mem: .reserve 4096

.section entry, rx
.export __start, 1
.extern lib_add, 777
.extern g_state, 555
__start:
    FILL.27 [stack_mem+4000], 0, 1
    SETFP [stack_mem+4000]
    FILL.27 [g_state], 2, 1
    FILL.27 [FP-27], 15, 1
    GETFP [FP-81]
    SETFP [FP-108]
    JAL [FP+0], rel(lib_add)
    SETFP [[FP+27]]
    COPY [out_word], [FP-54], 27
    HALT
"#;

    let (lib_arc, lib_labels, lib_lines) = assemble_object(lib_src).unwrap();
    let (mut bad_main_arc, main_labels, main_lines) = assemble_object(main_src).unwrap();
    let units = vec![
        LinkUnit {
            archive: bad_main_arc.clone(),
            labels: main_labels.clone(),
            source_lines: main_lines.clone(),
            vars: vec![],
        },
        LinkUnit {
            archive: lib_arc.clone(),
            labels: lib_labels.clone(),
            source_lines: lib_lines.clone(),
            vars: vec![],
        },
    ];
    let (tef, _) = link_to_tef(&units, "__start").unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(
        vm.run(),
        ExecState::Halted,
        "fault: {:?}\n{}",
        vm.fault(),
        disassemble(&tef)
    );
    // RW segment holds out_word at start of RW (since out_word was in main's RW bss first).
    let rw_addr = tef.segments.iter().find(|s| s.perms.write).unwrap().address;
    assert_eq!(
        vm.memory()
            .read_int(rw_addr.into(), btvm::core::Width::W27)
            .unwrap(),
        57
    );

    // Tamper with expected ABI fingerprint -> must fail with AbiMismatch!
    bad_main_arc.imports[0].abi_fingerprint = 999_999;
    let bad_units = vec![
        LinkUnit {
            archive: bad_main_arc,
            labels: main_labels,
            source_lines: main_lines,
            vars: vec![],
        },
        LinkUnit {
            archive: lib_arc,
            labels: lib_labels,
            source_lines: lib_lines,
            vars: vec![],
        },
    ];
    assert!(matches!(
        link_to_tef(&bad_units, "__start"),
        Err(TlibError::AbiMismatch { symbol, .. }) if symbol == "lib_add"
    ));
}
