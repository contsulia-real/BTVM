use super::*;
use crate::{compile_to_mir, compile_to_tef};
use btvm::vm::{ExecState, Vm};

#[test]
fn licm_hoists_loop_constants_and_preserves_pack_temp_slots() {
    let src = r#"
        func tight_sum(limit: i27) -> i27 {
            var sum: i27 = 0
            var n: i27 = limit
            while n > 1 {
                sum += n
                n -= 2
            }
            return sum
        }

        func nested_loops(rows: i27, cols: i27) -> i27 {
            var total: i27 = 0
            var i: i27 = 0
            while i < rows {
                var j: i27 = 0
                while j < cols {
                    total += j + 2
                    j += 1
                }
                i += 1
            }
            return total
        }

        func main() -> i27 {
            if tight_sum(10) == 30 && nested_loops(3, 4) == 42 {
                return 0
            }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let tight = mir.funcs.iter().find(|f| f.symbol == "tight_sum").unwrap();
    let loop_bb = tight
        .blocks
        .iter()
        .find(|bb| matches!(bb.term, MirTerm::BranchCmp { gt_bb, .. } if gt_bb == bb.id))
        .unwrap_or_else(|| panic!("expected rotated BranchCmp loop in tight_sum:\n{tight:?}"));
    assert!(
        !loop_bb
            .stmts
            .iter()
            .any(|s| matches!(s, MirStmt::ConstInt { .. })),
        "rotated loop block still contains ConstInt in tight_sum:\n{tight:?}"
    );

    let tasm = crate::compile_to_tasm(src).unwrap();
    let start = tasm.find("__fn_tight_sum:").unwrap();
    let end = tasm[start..].find("__fn_nested_loops:").unwrap() + start;
    let tight_asm = &tasm[start..end];
    assert!(tight_asm.contains("BRCMP.27"), "tight_asm:\n{tight_asm}");
    let loop_lbl = format!("__fn_tight_sum_bb{}:", loop_bb.id.0);
    let loop_pos = tight_asm.find(&loop_lbl).unwrap();
    let ret_pos = tight_asm[loop_pos..]
        .find("JMP [FP+0]")
        .map_or(tight_asm.len(), |off| loop_pos + off);
    assert!(
        !tight_asm[loop_pos..ret_pos].contains("FILL.27"),
        "rotated loop still contains FILL.27:\n{tight_asm}"
    );

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn licm_does_not_regress_loop_var_const_assign() {
    let src = r#"
        func main() -> i27 {
            var i: i27 = 0
            var x: i27 = 7
            while i < 4 {
                if i == 2 {
                    x = 0
                }
                x += 1
                i += 1
            }
            if x == 2 { return 0 }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let main = &mir.funcs[mir.main_id.0];
    let has_zero_assign = main.blocks.iter().skip(1).any(|bb| {
        bb.stmts
            .iter()
            .any(|s| matches!(s, MirStmt::ConstInt { value: 0, .. }))
    });
    assert!(has_zero_assign, "x = 0 inside loop should remain ConstInt");

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn brs_zero_compare_specialization() {
    let src = r#"
        func check_signs(a: i27, t: trit) -> i27 {
            var score: i27 = 0
            if a > 0 { score += 1 }
            if 0 < a { score += 2 }
            if a == 0 { score += 4 }
            if t == 0t0 { score += 8 }
            return score
        }

        func main() -> i27 {
            if check_signs(-5, 0t0) == 8 && check_signs(0, 0t0) == 12 && check_signs(5, 0t+) == 3 {
                return 0
            }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let f = mir
        .funcs
        .iter()
        .find(|f| f.symbol == "check_signs")
        .unwrap();
    let brs_count = f
        .blocks
        .iter()
        .filter(|bb| matches!(bb.term, MirTerm::BranchSign { .. }))
        .count();
    assert_eq!(brs_count, 4, "expected 4 BranchSign terms:\n{f:#?}");

    let tasm = crate::compile_to_tasm(src).unwrap();
    assert!(tasm.contains("BRS.27"));
    assert!(tasm.contains("BRS.1"));

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn loop_rotation_turns_while_into_tail_tested_loop() {
    let src = r#"
        func main() -> i27 {
            var sum: i27 = 0
            var n: i27 = 100
            while n > 0 {
                sum += n
                n -= 1
            }
            if sum == 5050 { return 0 }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    let main = &mir.funcs[mir.main_id.0];
    let self_loop = main.blocks.iter().find(|bb| {
        matches!(
            bb.term,
            MirTerm::BranchSign { gt_bb, .. } if gt_bb == bb.id
        )
    });
    assert!(
        self_loop.is_some(),
        "expected rotated self-loop:\n{main:#?}"
    );
    let loop_bb = self_loop.unwrap();
    assert_eq!(
        loop_bb
            .stmts
            .iter()
            .filter(|s| !matches!(s, MirStmt::SourceLine(_) | MirStmt::LifetimeStart(_)))
            .count(),
        2
    );

    let tasm = crate::compile_to_tasm(src).unwrap();
    assert!(tasm.contains("BRS.27"));

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn small_leaf_inlining_eliminates_call_and_preserves_by_addr() {
    let src = r#"
        func bump_and_sum(var acc: i27, step: i27) -> i27 {
            acc += step * 2
            return acc + 1
        }

        func main() -> i27 {
            var total: i27 = 5
            var sum_ret: i27 = 0
            var i: i27 = 1
            while i <= 3 {
                sum_ret += bump_and_sum(total, i)
                i += 1
            }
            // total = 5 + 2 + 4 + 6 = 17; returns = 8 + 12 + 18 = 38
            if total == 17 && sum_ret == 38 { return 0 }
            return 1
        }
    "#;
    let mir = compile_to_mir(src).unwrap();
    assert_eq!(mir.funcs.len(), 1);
    let main = &mir.funcs[0];
    assert!(
        !main
            .blocks
            .iter()
            .flat_map(|bb| bb.stmts.iter())
            .any(|s| matches!(s, MirStmt::Call { .. })),
        "expected loop-hot leaf helper call to be inlined:\n{main:#?}"
    );

    let tef = compile_to_tef(src).unwrap();
    let mut vm = Vm::load(&tef).unwrap();
    assert_eq!(vm.run(), ExecState::Halted);
    assert_eq!(vm.exit_code(), Some(0));
}
