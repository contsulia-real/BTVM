use btvm::core::{H, Width, decode_balanced_i64, encode_balanced_i64};
use btvm::isa::{DecodeError, decode_instruction};
use btvm::tef::TefProgram;
use btvm::vm::{ExecState, FaultDetail, FaultKind, ScheduleMode, Vm};
use tasm::{assemble, disassemble};

const MODES: [ScheduleMode; 2] = [ScheduleMode::RoundRobin, ScheduleMode::BankParallel];
const RECURSIVE: &str = include_str!("../examples/ati_recursive_parallel.tasm");

fn program(source: &str) -> TefProgram {
    let program = assemble(source).unwrap();
    assert_eq!(assemble(&disassemble(&program)).unwrap(), program);
    program
}

fn word(vm: &Vm, address: i64) -> i64 {
    vm.memory().read_int(address.into(), Width::W27).unwrap()
}

#[test]
fn twelve_forms_resolve_in_every_address_and_control_role() {
    // PC of the instruction under test is 500, its frame anchor is 2000.
    for (prefix, base) in [("abs", 0), ("rel", 500), ("fp", 2000)] {
        for width in [9, 27] {
            for indirect in [false, true] {
                for op in [
                    "GETFP", "SETFP", "JMP", "JAL", "SPAWN", "BR3", "BRS.27", "BRCMP.27",
                ] {
                    let address = if matches!(op, "GETFP" | "SETFP") {
                        6000
                    } else {
                        3000
                    };
                    let offset = if indirect { 5000 } else { address } - base;
                    let mut operand = format!("{prefix}{width}({offset})");
                    if indirect {
                        operand = format!("[{operand}]");
                    }
                    let instruction = match op {
                        "GETFP" | "SETFP" => format!("{op} [{operand}]"),
                        "JMP" => format!("JMP {operand}"),
                        "JAL" => format!("JAL [6100], {operand}"),
                        "SPAWN" => format!("SPAWN [6100], {operand}, [FP+123]"),
                        "BRCMP.27" => format!("{op} [6100], [6100], next, {operand}, next"),
                        _ => format!("{op} [6100], next, {operand}, next"),
                    };
                    let source = format!(
                        ".entry 0\n.segment init, 0, x\nSETFP [2000]\nJMP 500
                        .segment code, 500, x\n{instruction}\nHALT
                        .segment target, 3000, x\nHALT
                        .segment pointer, 5000, r\n.word {address}
                        .segment dest, 6000, rw\n.word 0\n.segment link, 6100, rw\n.word 0"
                    );
                    let image = program(&source);
                    let mut vm = Vm::load(&image).unwrap();
                    assert_eq!(vm.run(), ExecState::Halted, "{instruction}");
                    match op {
                        "GETFP" => assert_eq!(word(&vm, 6000), 2000),
                        "SETFP" => assert_eq!(vm.fp(), 6000),
                        "SPAWN" => {
                            assert_eq!(word(&vm, 6100), 1);
                            let child = vm.controller(1).unwrap();
                            assert_eq!(
                                (child.pc(), child.fp(), child.exec_state()),
                                (3000, 2123, ExecState::Halted)
                            );
                        }
                        "JAL" => {
                            let code = image.segments.iter().find(|s| s.address == 500).unwrap();
                            assert_eq!(word(&vm, 6100), 500 + code.memory_size - 6);
                            assert_eq!(vm.pc(), 3000);
                        }
                        _ => assert_eq!(vm.pc(), 3000, "{instruction}"),
                    }
                }
            }
        }
    }
}

#[test]
fn escape_subtags_validate_before_fetching_the_offset() {
    for (op, skip, allow_next) in [
        ("GETFP [FP]", 9, false),
        ("JMP FP", 6, false),
        ("JAL [0], FP", 17, false),
        ("SPAWN [0], FP, [0]", 20, false),
        ("BR3 [0], FP, next, next", 17, true),
        ("BRS.27 [0], FP, next, next", 17, true),
        ("BRCMP.27 [0], [0], FP, next, next", 28, true),
    ] {
        let image = program(&format!(".entry 0\n.segment code, 0, x\n{op}"));
        let segment = &image.segments[0];
        for sub in -4..=4 {
            let mut bytes = segment.data[..skip + 2].to_vec();
            assert_eq!(decode_balanced_i64(&bytes[skip..]).unwrap(), 4);
            bytes.extend(encode_balanced_i64(sub, 2).unwrap());
            let decode = |limit: usize| {
                let mut cursor = 0;
                decode_instruction(&mut |width| {
                    let start = cursor;
                    cursor += width;
                    bytes[..limit]
                        .get(start..cursor)
                        .map(<[_]>::to_vec)
                        .ok_or((start, width))
                })
            };
            assert_eq!(decode(skip + 3), Err(DecodeError::Fetch((skip + 2, 2))));
            let end = skip + 4;
            let expected = match sub {
                -2 | 2 => DecodeError::Fetch((end, 27)),
                -1 | 1 => DecodeError::Fetch((end, 9)),
                0 if allow_next => DecodeError::Fetch((end, 2)),
                _ => DecodeError::IllegalInstruction,
            };
            assert_eq!(decode(end), Err(expected.clone()), "{op}, {sub}");
            if expected == DecodeError::IllegalInstruction {
                let mut invalid = image.clone();
                invalid.segments[0].data = bytes;
                invalid.segments[0].memory_size = end as i64;
                let raw = disassemble(&invalid);
                assert!(raw.contains(".trits"));
                assert_eq!(assemble(&raw).unwrap(), invalid);
            }
        }
    }
}

#[test]
fn fp_restoration_unmapped_values_and_overflow_are_atomic() {
    let source = format!(
        ".entry 0\n.segment code, 0, x\nSETFP [1270]\nSETFP [FP-270]\nGETFP [1100]\nSETFP [[FP+27]]\nSETFP [FP+1]\n.segment slot, 1027, r\n.word {H}\n.segment saved, 1100, rw\n.word 0"
    );
    let mut vm = Vm::load(&program(&source)).unwrap();
    for _ in 0..4 {
        vm.step();
    }
    let pc = vm.pc();
    assert_eq!(vm.run(), ExecState::Faulted);
    assert_eq!((vm.fp(), vm.pc(), word(&vm, 1100)), (H, pc, 1000));
    let fault = vm.fault().unwrap();
    assert_eq!(fault.kind, FaultKind::AddressOverflow);
    assert_eq!(fault.detail, Some(FaultDetail::Address(i128::from(H) + 1)));
}

#[test]
fn spawn_resolves_target_frame_fallthrough_then_destination() {
    for (target, frame, entry, expected, kind) in [
        ("[101]", "[[202]]", H - 41, 101, FaultKind::UnmappedMemory),
        ("101", "[[202]]", H - 41, 202, FaultKind::UnmappedMemory),
        ("101", "[202]", H - 41, H + 1, FaultKind::AddressOverflow),
        ("101", "[202]", 0, 303, FaultKind::AccessViolation),
    ] {
        let source = format!(
            ".entry {entry}\n.segment code, {entry}, x\nSPAWN [303], {target}, {frame}\n.segment out, 303, r\n.word -7"
        );
        let mut vm = Vm::load(&program(&source)).unwrap();
        assert_eq!(vm.run(), ExecState::Faulted);
        assert_eq!(
            (vm.pc(), vm.fp(), vm.controllers().len(), word(&vm, 303)),
            (entry, 0, 1, -7)
        );
        assert_eq!(vm.fault().unwrap().kind, kind);
        assert_eq!(
            vm.fault().unwrap().detail,
            Some(FaultDetail::Address(expected.into()))
        );
    }
}

#[test]
fn utf8_emits_one_tryte_per_byte_and_errors_at_the_directive() {
    let header = ".entry 0\n.segment code, 0, x\nHALT\n.segment data, 100, r\n";
    let image = program(&format!(
        r#"{header}.utf8 ""
.utf8 "A;中文\n\r\t\\\"\0" ; comment
.tryte -1"#
    ));
    let data = &image.segments[1].data;
    let expected: Vec<_> = "A;中文\n\r\t\\\"\0"
        .bytes()
        .map(i64::from)
        .chain([-1])
        .collect();
    assert_eq!(data.len(), expected.len() * 9);
    assert_eq!(
        data.as_chunks::<9>()
            .0
            .iter()
            .map(|t| decode_balanced_i64(t).unwrap())
            .collect::<Vec<_>>(),
        expected
    );
    for (line, body) in [
        (5, r#".utf8 "\x""#),
        (5, r#".utf8 "abc"#),
        (5, r#".utf8 "" junk"#),
        (6, ".reserve 0\n.utf8 \"\""),
    ] {
        assert_eq!(assemble(&format!("{header}{body}")).unwrap_err().line, line);
    }
}

#[test]
fn recursive_stacks_are_identical_trit_for_trit_in_both_schedulers() {
    for single in [true, false] {
        let source = if single {
            RECURSIVE.replace(
                ".entry main",
                ".entry solo\n.segment boot, -100, x\nsolo: SETFP [root_a]\nJMP worker",
            )
        } else {
            RECURSIVE.to_owned()
        };
        let image = program(&source);
        let [serial, parallel] = MODES.map(|mode| {
            let mut vm = Vm::load(&image).unwrap();
            vm.set_schedule_mode(mode);
            assert_eq!(vm.run(), ExecState::Halted);
            assert!(!vm.any_faulted());
            assert_eq!(
                vm.controllers().iter().map(|c| c.fp()).collect::<Vec<_>>(),
                if single {
                    vec![24096]
                } else {
                    vec![6000, 24096, 44096]
                }
            );
            assert_eq!(word(&vm, 24096 + 54), 300);
            vm
        });
        if !single {
            assert!(parallel.max_parallel_batch_size() >= 2);
        }
        for seg in &image.segments {
            let snapshot = |vm: &Vm| {
                vm.inspect_memory(seg.address.into(), seg.memory_size as usize)
                    .unwrap()
            };
            assert_eq!(snapshot(&serial), snapshot(&parallel));
        }
    }
}

#[test]
fn recursive_stack_guard_faults_on_first_touch() {
    for (guard, kind) in [
        ("", FaultKind::UnmappedMemory),
        (
            ".segment guard, 19500, none\n.reserve 500",
            FaultKind::AccessViolation,
        ),
    ] {
        let source = RECURSIVE.replace(".word 24", ".word 40") + "\n" + guard;
        let image = program(&source);
        for mode in MODES {
            let mut vm = Vm::load(&image).unwrap();
            vm.set_schedule_mode(mode);
            vm.run();
            let fault = vm.controller(1).unwrap().fault().unwrap();
            assert_eq!(fault.kind, kind);
            assert!(
                matches!(fault.detail,Some(FaultDetail::Address(a)) if (19500..20000).contains(&a))
            );
            assert_eq!(vm.controller(2).unwrap().exec_state(), ExecState::Halted);
            assert_eq!(vm.inspect_memory(6108, 2).unwrap(), [-1, 0]);
        }
    }
}

#[test]
fn join_wakeup_rechecks_destination_and_propagates_a_new_fault() {
    let source = ".entry 0\n.segment code, 0, x
        SPAWN [1000], middle, [0]
        JOIN [1100], [1000]
        HALT
        middle: SPAWN [1027], leaf, [0]
        JOIN [1200], [1027]
        HALT
        leaf: YIELD
        YIELD
        HALT
        .segment ids, 1000, rw\n.zero 54
        .segment outer_status, 1100, rw\n.trit 1
        .segment inner_status, 1200, rw\n.trit 1";
    let image = program(source);
    for (permission, kind) in [
        (None, FaultKind::UnmappedMemory),
        (Some("r"), FaultKind::AccessViolation),
    ] {
        for mode in MODES {
            let mut vm = Vm::load(&image).unwrap();
            for _ in 0..10 {
                if vm.controller(1).is_some_and(|c| c.is_waiting())
                    && vm.controller(0).unwrap().is_waiting()
                {
                    break;
                }
                vm.step();
            }
            assert!(
                vm.controller(0).unwrap().is_waiting() && vm.controller(1).unwrap().is_waiting()
            );
            let join_pc = vm.controller(1).unwrap().pc();
            // Replace the mapping between the two phases through the host API.
            let mut replacement = image.clone();
            replacement.segments.retain_mut(|seg| {
                if seg.address == 1200 {
                    seg.perms.write = false;
                    return permission.is_some();
                }
                seg.data = vm
                    .inspect_memory(seg.address.into(), seg.memory_size as usize)
                    .unwrap();
                true
            });
            let mut remapped = Vm::load(&replacement).unwrap();
            std::mem::swap(vm.memory_mut(), remapped.memory_mut());
            vm.set_schedule_mode(mode);
            assert_eq!(vm.run(), ExecState::Halted);
            let middle = vm.controller(1).unwrap();
            assert_eq!(
                (middle.exec_state(), middle.pc()),
                (ExecState::Faulted, join_pc)
            );
            assert_eq!(middle.fault().unwrap().kind, kind);
            assert_eq!(
                middle.fault().unwrap().detail,
                Some(FaultDetail::Address(1200))
            );
            assert_eq!(vm.inspect_memory(1100, 1).unwrap(), [-1]);
            if permission.is_some() {
                assert_eq!(vm.inspect_memory(1200, 1).unwrap(), [1]);
            }
        }
    }
}

#[test]
fn fp_syntax_selects_width_and_encodes_the_specified_subtags() {
    for (syntax, tag, offset, width) in [
        ("FP", -1, 0, 9),
        ("FP-9841", -1, -9841, 9),
        ("FP+9842", -2, 9842, 27),
        ("FP+label-label", -2, 0, 27),
        ("[FP+27]", 1, 27, 9),
        ("[FP-9842]", 2, -9842, 27),
        ("[fp27(2)]", 2, 2, 27),
        ("fp9(label)", -1, 0, 9),
    ] {
        let image = program(&format!(
            ".entry 0\n.segment code, 0, x\nlabel: JMP {syntax}"
        ));
        let data = &image.segments[0].data;
        assert_eq!(data.len(), 10 + width);
        assert_eq!(decode_balanced_i64(&data[6..8]).unwrap(), 4);
        assert_eq!(decode_balanced_i64(&data[8..10]).unwrap(), tag);
        assert_eq!(decode_balanced_i64(&data[10..]).unwrap(), offset);
    }
    for invalid in [
        "FILL.27 [0], FP, 1",
        "SETFP [10+FP]",
        "JMP abs9(FP)",
        "SPAWN [0], 0",
    ] {
        assert_eq!(
            assemble(&format!(".entry 0\n.segment code, 0, x\n{invalid}"))
                .unwrap_err()
                .line,
            3
        );
    }
}
