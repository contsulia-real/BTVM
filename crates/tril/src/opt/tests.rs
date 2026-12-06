use super::layout::*;
use super::liveness::*;
use super::*;
use crate::ast::BinaryOp;
use crate::types::Type;
use crate::{compile_to_mir, compile_to_tef};
use btvm::vm::{ExecState, Vm};

#[test]
fn folds_constants_identities_and_unreachable_branches() {
    let src = r#"
        func main() -> i27 {
            val a: i27 = 3 * 4 + 5
            val b: i27 = a - 0
            if true {
                return b * 1 + 0
            } else {
                return 1 / 0
            }
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let main = &mir.funcs[mir.main_id.0];
    assert_eq!(main.blocks.len(), 1);
    assert!(matches!(main.blocks[0].term, MirTerm::Return));
    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(17));
}

#[test]
fn preserves_trapping_div_and_asm_barriers() {
    let div_zero = r#"
        func main() -> i27 {
            val x = 10
            val y = x - 10
            return x / y
        }
    "#;
    let tef = compile_to_tef(div_zero).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Faulted);

    let asm_src = r#"
        func main() -> i27 {
            var x: i27 = 5
            unsafe {
                asm { ADD.27 [x], [x], [x], 1 }
            }
            return x + 1
        }
    "#;
    let tef = compile_to_tef(asm_src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(11));
}

#[test]
fn preserves_reused_stack_slots_and_string_from_raw_parts() {
    let src = r#"
        func main() -> i27 {
            val a = "Hello, Tril!"
            val view = unsafe { string.from_raw_parts(a.data_addr(), a.len(), -1) }
            if view != a { return 4 }
            return 0
        }
    "#;
    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn cross_block_constant_prop_and_cfg_simplification() {
    let src = r#"
        func main() -> i27 {
            x: i27 = 5
            var y: i27 = 0
            if x > 0 {
                y = x + 2
            } else {
                y = 99
            }
            if y == 7 {
                return 42
            } else {
                return 1
            }
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let main = &mir.funcs[mir.main_id.0];
    assert_eq!(main.blocks.len(), 1);
    assert!(matches!(main.blocks[0].term, MirTerm::Return));

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(42));
}

#[test]
fn cross_block_dead_write_and_empty_goto_threading() {
    // Build a synthetic MIR function with an empty goto block, identical branch targets,
    // and a predecessor write whose local is never read in any successor.
    let types = TypeRegistry::new();
    let x_id = LocalId(0);
    let y_id = LocalId(1);
    let dead_id = LocalId(2);
    let cond_id = LocalId(3);
    let mut func = MirFunc {
        id: crate::hir::FuncId(0),
        symbol: "synthetic".to_string(),
        has_sret: false,
        params: Vec::new(),
        return_type: Type::I27,
        io_size: 27,
        locals: vec![
            MirLocal {
                id: x_id,
                name: "x".to_string(),
                ty: Type::I27,
                fp_neg_offset: 27,
            },
            MirLocal {
                id: y_id,
                name: "y".to_string(),
                ty: Type::I27,
                fp_neg_offset: 54,
            },
            MirLocal {
                id: dead_id,
                name: "dead".to_string(),
                ty: Type::I27,
                fp_neg_offset: 81,
            },
            MirLocal {
                id: cond_id,
                name: "cond".to_string(),
                ty: Type::Bool,
                fp_neg_offset: 82,
            },
        ],
        locals_trits: 82,
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    MirStmt::ConstInt {
                        dst: Place::local(dead_id, Type::I27),
                        value: 123,
                    },
                    MirStmt::ConstInt {
                        dst: Place::local(x_id, Type::I27),
                        value: 10,
                    },
                    MirStmt::ConstBool {
                        dst: Place::local(cond_id, Type::Bool),
                        value: true,
                    },
                ],
                term: MirTerm::BranchBool {
                    cond: Place::local(cond_id, Type::Bool),
                    true_bb: BlockId(1),
                    false_bb: BlockId(1),
                },
            },
            BasicBlock {
                id: BlockId(1),
                stmts: Vec::new(),
                term: MirTerm::Goto(BlockId(2)),
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![
                    MirStmt::Binary {
                        dst: Place::local(y_id, Type::I27),
                        op: BinaryOp::Add,
                        lhs: Place::local(x_id, Type::I27),
                        rhs: Place::local(x_id, Type::I27),
                    },
                    MirStmt::Copy {
                        dst: Place::return_slot(Type::I27),
                        src: Place::local(y_id, Type::I27),
                    },
                ],
                term: MirTerm::Return,
            },
        ],
        extern_link: None,
        source_file: None,
        source_line: 0,
    };
    optimize_func(&mut func, &types);
    assert_eq!(func.blocks.len(), 1);
    assert!(!func.blocks[0].stmts.iter().any(|s| {
        matches!(s, MirStmt::ConstInt { dst, .. } if dst.root == PlaceRoot::Local(dead_id))
    }));
    assert!(func.blocks[0].stmts.iter().any(|s| {
        matches!(s, MirStmt::ConstInt { dst, value: 20 } if dst.root == PlaceRoot::ReturnSlot)
    }));
}

#[test]
fn cross_block_liveness_preserves_reads_and_overlapping_slots() {
    let types = TypeRegistry::new();
    let a_id = LocalId(0);
    let b_id = LocalId(1);
    let cond_id = LocalId(2);
    // `a` and `b` share the exact same physical offset (`27`); reading `b` in successor
    // must keep `a`'s write in predecessor if `b` overlaps `a`.
    let mut func = MirFunc {
        id: crate::hir::FuncId(0),
        symbol: "overlap".to_string(),
        has_sret: false,
        params: Vec::new(),
        return_type: Type::I27,
        io_size: 27,
        locals: vec![
            MirLocal {
                id: a_id,
                name: "a".to_string(),
                ty: Type::I27,
                fp_neg_offset: 27,
            },
            MirLocal {
                id: b_id,
                name: "b".to_string(),
                ty: Type::I27,
                fp_neg_offset: 27,
            },
            MirLocal {
                id: cond_id,
                name: "cond".to_string(),
                ty: Type::Bool,
                fp_neg_offset: 28,
            },
        ],
        locals_trits: 28,
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![MirStmt::ConstInt {
                    dst: Place::local(a_id, Type::I27),
                    value: 7,
                }],
                term: MirTerm::BranchBool {
                    cond: Place::local(cond_id, Type::Bool),
                    true_bb: BlockId(1),
                    false_bb: BlockId(2),
                },
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![MirStmt::Copy {
                    dst: Place::return_slot(Type::I27),
                    src: Place::local(b_id, Type::I27),
                }],
                term: MirTerm::Return,
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![MirStmt::ConstInt {
                    dst: Place::return_slot(Type::I27),
                    value: 0,
                }],
                term: MirTerm::Return,
            },
        ],
        extern_link: None,
        source_file: None,
        source_line: 0,
    };
    optimize_func(&mut func, &types);
    assert!(func.blocks[0].stmts.iter().any(|s| {
        matches!(s, MirStmt::ConstInt { dst, value: 7 } if dst.root == PlaceRoot::Local(a_id))
    }));
}

#[test]
fn prunes_unreachable_functions_and_vtables_safely() {
    let src = r#"
        use std.algo

        val G_BASE: i27 = 5

        interface Greet {
            func tag(self) -> i27
        }
        struct DeadStruct: Greet {
            pub x: i27
            pub func tag(self) -> i27 { return self.x }
        }
        struct LiveStruct: Greet {
            pub y: i27
            pub func tag(self) -> i27 { return self.y }
        }

        func dead_helper(k: i27) -> i27 {
            val d = DeadStruct { x: k }
            val v: Greet = d as Greet
            return v.tag()
        }

        func live_helper(xs: list<i27>) -> i27 {
            val ls = LiveStruct { y: G_BASE }
            val v: Greet = ls as Greet
            return algo.min(xs).unwrap_or(0) + v.tag()
        }

        func main() -> i27 {
            var xs = list<i27>.new()
            xs.push(11)
            xs.push(3)
            return live_helper(xs)
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    assert!(mir.funcs.iter().any(|f| f.symbol.contains("live_helper")));
    assert!(!mir.funcs.iter().any(|f| f.symbol.contains("dead_helper")));
    assert!(!mir.funcs.iter().any(|f| f.symbol.contains("cmp_string")));
    assert!(mir.funcs.iter().any(|f| f.symbol == "__init_globals"));
    assert_eq!(mir.vtables.len(), 1);

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(8));
}

#[test]
fn forwards_single_use_temp_copies_and_preserves_width_and_liveness() {
    let types = TypeRegistry::new();
    let x_id = LocalId(0);
    let y_id = LocalId(1);
    let tmp_id = LocalId(2);
    let cond_tmp = LocalId(3);
    let cond_keep = LocalId(4);
    let mut func = MirFunc {
        id: crate::hir::FuncId(0),
        symbol: "fwd".to_string(),
        has_sret: false,
        params: Vec::new(),
        return_type: Type::I27,
        io_size: 27,
        locals: vec![
            MirLocal {
                id: x_id,
                name: "x".to_string(),
                ty: Type::I27,
                fp_neg_offset: 27,
            },
            MirLocal {
                id: y_id,
                name: "y".to_string(),
                ty: Type::I27,
                fp_neg_offset: 54,
            },
            MirLocal {
                id: tmp_id,
                name: "tmp".to_string(),
                ty: Type::I27,
                fp_neg_offset: 81,
            },
            MirLocal {
                id: cond_tmp,
                name: "cond_tmp".to_string(),
                ty: Type::Bool,
                fp_neg_offset: 82,
            },
            MirLocal {
                id: cond_keep,
                name: "cond_keep".to_string(),
                ty: Type::Bool,
                fp_neg_offset: 83,
            },
        ],
        locals_trits: 83,
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    MirStmt::ConstInt {
                        dst: Place::local(x_id, Type::I27),
                        value: 10,
                    },
                    MirStmt::ConstInt {
                        dst: Place::local(y_id, Type::I27),
                        value: 5,
                    },
                    MirStmt::Binary {
                        dst: Place::local(tmp_id, Type::I27),
                        op: BinaryOp::Add,
                        lhs: Place::local(x_id, Type::I27),
                        rhs: Place::local(y_id, Type::I27),
                    },
                    MirStmt::Copy {
                        dst: Place::local(x_id, Type::I27),
                        src: Place::local(tmp_id, Type::I27),
                    },
                    MirStmt::Binary {
                        dst: Place::local(cond_tmp, Type::Bool),
                        op: BinaryOp::Lt,
                        lhs: Place::local(x_id, Type::I27),
                        rhs: Place::local(y_id, Type::I27),
                    },
                    MirStmt::Copy {
                        dst: Place::local(cond_keep, Type::Bool),
                        src: Place::local(cond_tmp, Type::Bool),
                    },
                ],
                term: MirTerm::BranchBool {
                    cond: Place::local(cond_tmp, Type::Bool),
                    true_bb: BlockId(1),
                    false_bb: BlockId(1),
                },
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![MirStmt::Copy {
                    dst: Place::return_slot(Type::I27),
                    src: Place::local(x_id, Type::I27),
                }],
                term: MirTerm::Return,
            },
        ],
        extern_link: None,
        source_file: None,
        source_line: 0,
    };
    let ranges = compute_local_ranges(&func, &types);
    let addr_taken = vec![false; func.locals.len()];
    let all_trackable = LiveRanges::all_trackable(&addr_taken, &ranges);
    let live_out = LiveRanges::from_locals([x_id], &addr_taken, &ranges);
    assert!(forward_single_use_temp_copies(
        &mut func.blocks[0],
        &live_out,
        &addr_taken,
        &all_trackable,
        &ranges,
    ));
    // `Binary Add` forwarded straight into `x_id`; `cond_tmp` is STILL live for BranchBool so NOT dropped.
    assert!(func.blocks[0].stmts.iter().any(|s| {
        matches!(
            s,
            MirStmt::Binary {
                dst,
                op: BinaryOp::Add,
                lhs,
                rhs
            } if dst.root == PlaceRoot::Local(x_id)
                && lhs.root == PlaceRoot::Local(x_id)
                && rhs.root == PlaceRoot::Local(y_id)
        )
    }));
    assert!(func.blocks[0].stmts.iter().any(|s| {
        matches!(
            s,
            MirStmt::Copy { dst, src }
                if dst.root == PlaceRoot::Local(cond_keep)
                    && src.root == PlaceRoot::Local(cond_tmp)
        )
    }));
}

#[test]
fn compacts_unused_locals_while_preserving_overlap_clusters() {
    let types = TypeRegistry::new();
    let a_id = LocalId(0);
    let dead_id = LocalId(1);
    let u1_id = LocalId(2);
    let u2_id = LocalId(3);
    let mut func = MirFunc {
        id: crate::hir::FuncId(0),
        symbol: "compact".to_string(),
        has_sret: false,
        params: Vec::new(),
        return_type: Type::I27,
        io_size: 27,
        locals: vec![
            MirLocal {
                id: a_id,
                name: "a".to_string(),
                ty: Type::I27,
                fp_neg_offset: 27, // [0..27)
            },
            MirLocal {
                id: dead_id,
                name: "dead".to_string(),
                ty: Type::I27,
                fp_neg_offset: 54, // [27..54) -> dead gap
            },
            MirLocal {
                id: u1_id,
                name: "u1".to_string(),
                ty: Type::I27,
                fp_neg_offset: 81, // [54..81)
            },
            MirLocal {
                id: u2_id,
                name: "u2".to_string(),
                ty: Type::Bool,
                fp_neg_offset: 55, // [54..55) overlaps u1
            },
        ],
        locals_trits: 81,
        blocks: vec![BasicBlock {
            id: BlockId(0),
            stmts: vec![
                MirStmt::LifetimeStart(dead_id),
                MirStmt::ConstInt {
                    dst: Place::local(a_id, Type::I27),
                    value: 1,
                },
                MirStmt::ConstInt {
                    dst: Place::local(u1_id, Type::I27),
                    value: 2,
                },
                MirStmt::ConstBool {
                    dst: Place::local(u2_id, Type::Bool),
                    value: true,
                },
                MirStmt::Copy {
                    dst: Place::return_slot(Type::I27),
                    src: Place::local(a_id, Type::I27),
                },
            ],
            term: MirTerm::Return,
        }],
        extern_link: None,
        source_file: None,
        source_line: 0,
    };
    compact_unused_locals(&mut func, &types);
    assert_eq!(func.locals_trits, 54);
    assert_eq!(func.locals[a_id.0].fp_neg_offset, 27);
    assert_eq!(func.locals[u1_id.0].fp_neg_offset, 54);
    assert_eq!(func.locals[u2_id.0].fp_neg_offset, 28);
    assert!(
        !func.blocks[0]
            .stmts
            .iter()
            .any(|s| matches!(s, MirStmt::LifetimeStart(_)))
    );
}

#[test]
fn brcmp_fusion_all_int_ops_and_cmp3() {
    let src = r#"
        func cmp_i27(a: i27, b: i27) -> i27 {
            var mask: i27 = 0
            if a < b { mask += 1 }
            if a <= b { mask += 2 }
            if a > b { mask += 4 }
            if a >= b { mask += 8 }
            if a == b { mask += 16 }
            if a != b { mask += 32 }
            match (a cmp b) {
                0t- -> { mask += 64 }
                0t0 -> { mask += 128 }
                0t+ -> { mask += 256 }
            }
            return mask
        }

        func cmp_other(x: i3, y: i3, b1: bool, b2: bool, t1: trit, t2: trit) -> i27 {
            var acc: i27 = 0
            if x < y { acc += 1 }
            if b1 == b2 { acc += 2 }
            if t1 != t2 { acc += 4 }
            return acc
        }

        func main() -> i27 {
            val c1 = cmp_i27(3, 5)
            val c2 = cmp_i27(5, 5)
            val c3 = cmp_i27(7, 5)
            val c4 = cmp_other(-1, 2, true, true, 0t-, 0t+)
            if c1 == 99 && c2 == 154 && c3 == 300 && c4 == 7 {
                return 0
            }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let cmp_fn = mir.funcs.iter().find(|f| f.symbol == "cmp_i27").unwrap();
    let brcmp_count = cmp_fn
        .blocks
        .iter()
        .filter(|bb| matches!(bb.term, MirTerm::BranchCmp { .. }))
        .count();
    assert_eq!(brcmp_count, 7, "cmp_i27 MIR:\n{cmp_fn:#?}");

    let cmp_other = mir.funcs.iter().find(|f| f.symbol == "cmp_other").unwrap();
    assert_eq!(
        cmp_other
            .blocks
            .iter()
            .filter(|bb| matches!(bb.term, MirTerm::BranchCmp { .. }))
            .count(),
        3
    );

    let tasm = crate::compile_to_tasm(src).unwrap();
    assert!(tasm.contains("BRCMP.27"));
    assert!(tasm.contains("BRCMP.3"));
    assert!(tasm.contains("BRCMP.1"));
    assert!(!tasm.contains("    CMP.27"));
    assert!(!tasm.contains("cmp_lt"));

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn brcmp_fusion_skips_float_and_live_cond() {
    let src = r#"
        func check_float(x: f27, y: f27) -> i27 {
            if x < y { return 1 }
            return 0
        }

        func check_live_cond(a: i27, b: i27) -> i27 {
            val c: bool = a < b
            var res: i27 = 0
            if c { res = 10 }
            if c { res += 5 }
            return res
        }

        func main() -> i27 {
            if check_float(1.0, 2.0) == 1 && check_live_cond(1, 2) == 15 {
                return 0
            }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let float_fn = mir
        .funcs
        .iter()
        .find(|f| f.symbol == "check_float")
        .unwrap();
    assert!(
        !float_fn
            .blocks
            .iter()
            .any(|bb| matches!(bb.term, MirTerm::BranchCmp { .. }))
    );

    let live_fn = mir
        .funcs
        .iter()
        .find(|f| f.symbol == "check_live_cond")
        .unwrap();
    // `c` is live across the first branch, so first branch keeps BranchBool (no BranchCmp)
    // and the Binary Lt remains emitted before it.
    assert!(live_fn.blocks[0].stmts.iter().any(|s| matches!(
        s,
        MirStmt::Binary {
            op: BinaryOp::Lt,
            ..
        }
    )));
    assert!(!matches!(live_fn.blocks[0].term, MirTerm::BranchCmp { .. }));

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn brcmp_constant_folding() {
    let types = TypeRegistry::new();
    let a_id = LocalId(0);
    let b_id = LocalId(1);
    let mut func = MirFunc {
        id: crate::hir::FuncId(0),
        symbol: "fold_brcmp".to_string(),
        has_sret: false,
        params: Vec::new(),
        return_type: Type::I27,
        io_size: 27,
        locals: vec![
            MirLocal {
                id: a_id,
                name: "a".to_string(),
                ty: Type::I27,
                fp_neg_offset: 27,
            },
            MirLocal {
                id: b_id,
                name: "b".to_string(),
                ty: Type::I27,
                fp_neg_offset: 54,
            },
        ],
        locals_trits: 54,
        blocks: vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    MirStmt::ConstInt {
                        dst: Place::local(a_id, Type::I27),
                        value: 3,
                    },
                    MirStmt::ConstInt {
                        dst: Place::local(b_id, Type::I27),
                        value: 7,
                    },
                ],
                term: MirTerm::BranchCmp {
                    lhs: Place::local(a_id, Type::I27),
                    rhs: Place::local(b_id, Type::I27),
                    lt_bb: BlockId(1),
                    eq_bb: BlockId(2),
                    gt_bb: BlockId(3),
                },
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![MirStmt::ConstInt {
                    dst: Place::return_slot(Type::I27),
                    value: 11,
                }],
                term: MirTerm::Return,
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![MirStmt::ConstInt {
                    dst: Place::return_slot(Type::I27),
                    value: 22,
                }],
                term: MirTerm::Return,
            },
            BasicBlock {
                id: BlockId(3),
                stmts: vec![MirStmt::ConstInt {
                    dst: Place::return_slot(Type::I27),
                    value: 33,
                }],
                term: MirTerm::Return,
            },
        ],
        extern_link: None,
        source_file: None,
        source_line: 0,
    };
    optimize_func(&mut func, &types);
    assert_eq!(func.blocks.len(), 1);
    assert!(matches!(func.blocks[0].term, MirTerm::Return));
    assert!(func.blocks[0].stmts.iter().any(|s| matches!(
        s,
        MirStmt::ConstInt { dst, value: 11 } if *dst == Place::return_slot(Type::I27)
    )));
}

#[test]
fn eliminates_single_use_vec_temp_copy_and_dead_pure_arithmetic() {
    let vec_src = r#"
        func main() -> i27 {
            var a: vec<i27, 8> = [1; 8]
            val b: vec<i27, 8> = [2; 8]
            a = a + b
            val unused = a.sum() + 99
            return a.sum()
        }
    "#;
    let mir = compile_to_mir(vec_src).unwrap();
    let main_fn = &mir.funcs[mir.main_id.0];
    let vec_copy_count = main_fn
        .blocks
        .iter()
        .flat_map(|bb| bb.stmts.iter())
        .filter(|s| matches!(s, MirStmt::Copy { dst, .. } if matches!(dst.ty, Type::Vec(_))))
        .count();
    assert_eq!(
        vec_copy_count, 0,
        "expected zero vector temp copies: {main_fn:#?}"
    );

    let dead_src = r#"
        func compute(x: i27, y: i27) -> i27 {
            val dead = (x * 3 + y) - 7
            val _cmp = x < y
            return x + y
        }
        func main() -> i27 {
            return compute(10, 20)
        }
    "#;
    let tasm = crate::compile_to_tasm(dead_src).unwrap();
    assert!(
        !tasm.contains("MUL.27"),
        "expected dead arithmetic eliminated:\n{tasm}"
    );
}
