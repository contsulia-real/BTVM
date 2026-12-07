use super::*;
use crate::ir::*;

struct MockHost {
    mem: Vec<i64>, // 27-trit word slots addressed at base + 27 * i
    base: i64,
    allow_write: bool,
}

impl MockHost {
    fn new(base: i64, len_words: usize, allow_write: bool) -> Self {
        Self {
            mem: vec![0; len_words],
            base,
            allow_write,
        }
    }

    fn slot(&self, addr: i64) -> Option<usize> {
        let rel = addr - self.base;
        if rel < 0 || rel % 27 != 0 {
            return None;
        }
        let idx = (rel / 27) as usize;
        (idx < self.mem.len()).then_some(idx)
    }
}

impl JitHost for MockHost {
    fn check_region_rw(&mut self, start: i64, len: i64, write: bool) -> bool {
        if write && !self.allow_write {
            return false;
        }
        start >= self.base && start + len <= self.base + (self.mem.len() as i64) * 27
    }

    fn read_checked(&mut self, addr: i64, width: u8, ok: &mut bool) -> i64 {
        if width == 27
            && let Some(idx) = self.slot(addr)
        {
            *ok = true;
            return self.mem[idx];
        }
        *ok = false;
        0
    }

    fn write_checked(&mut self, addr: i64, width: u8, val: i64) -> bool {
        if !self.allow_write || width != 27 {
            return false;
        }
        if let Some(idx) = self.slot(addr) {
            self.mem[idx] = val;
            return true;
        }
        false
    }

    fn read_unchecked(&mut self, addr: i64, width: u8) -> i64 {
        debug_assert_eq!(width, 27);
        let idx = self.slot(addr).unwrap();
        self.mem[idx]
    }

    fn write_unchecked(&mut self, addr: i64, width: u8, val: i64) {
        debug_assert_eq!(width, 27);
        let idx = self.slot(addr).unwrap();
        self.mem[idx] = val;
    }

    fn copy_small_checked(&mut self, dst: i64, src: i64, len: u8) -> bool {
        if !self.allow_write || len != 27 {
            return false;
        }
        if let (Some(di), Some(si)) = (self.slot(dst), self.slot(src)) {
            self.mem[di] = self.mem[si];
            return true;
        }
        false
    }

    fn float_op(
        &mut self,
        _op: u8,
        _fmt_a: u8,
        _fmt_b: u8,
        _dst: i64,
        _a: i64,
        _b: i64,
        _has_b: bool,
    ) -> bool {
        false
    }

    fn fcmp_op(&mut self, _fmt: u8, _rel: i64, _ord: i64, _a: i64, _b: i64) -> bool {
        false
    }
}

#[test]
fn jit_executes_loop_with_wraparound_and_div_by_zero_fallback() {
    if !is_supported() {
        return;
    }
    let mut engine = JitEngine::try_new().unwrap();

    // Loop: sum i from 1..=100 into [FP-27], decrementing counter [FP-54].
    let region = JitRegion {
        entry_pc: 0,
        epoch: 1,
        blocks: vec![JitBlock {
            entry_pc: 0,
            ops: vec![
                JitOp {
                    pc: 0,
                    next_pc: 20,
                    kind: JitOpKind::IntBin1 {
                        op: JitBinOp::Add,
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        a: JitAddr::Fp(-27),
                        b: JitAddr::Fp(-54),
                    },
                },
                JitOp {
                    pc: 20,
                    next_pc: 40,
                    kind: JitOpKind::IntBin1 {
                        op: JitBinOp::Add,
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-54),
                        a: JitAddr::Fp(-54),
                        b: JitAddr::Fp(-81),
                    },
                },
                JitOp {
                    pc: 40,
                    next_pc: 60,
                    kind: JitOpKind::BrCmp {
                        width: JitWidth::W27,
                        a: JitAddr::Fp(-54),
                        b: JitAddr::Fp(-108),
                        targets: [JitAddr::Abs(60), JitAddr::Abs(60), JitAddr::Abs(0)],
                    },
                },
            ],
        }],
    };
    engine.compile(&region).unwrap();

    let mut host = MockHost::new(-270, 10, true);
    let fp = 0;
    host.write_unchecked(-27, 27, 0);
    host.write_unchecked(-54, 27, 100);
    host.write_unchecked(-81, 27, -1);
    host.write_unchecked(-108, 27, 0);

    let res = engine.execute(0, 1, fp, 10_000, &mut host).unwrap();
    assert_eq!(res.kind, JitExitKind::Branch);
    assert_eq!(res.exit_pc, 60);
    assert_eq!(res.steps, 300);
    assert_eq!(host.read_unchecked(-27, 27), 5050);
    assert_eq!(host.read_unchecked(-54, 27), 0);

    // Check DIV by zero returns Fallback at exact op.pc and flushes prior writes!
    let div_region = JitRegion {
        entry_pc: 100,
        epoch: 1,
        blocks: vec![JitBlock {
            entry_pc: 100,
            ops: vec![
                JitOp {
                    pc: 100,
                    next_pc: 120,
                    kind: JitOpKind::Fill1 {
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        imm: H,
                    },
                },
                JitOp {
                    pc: 120,
                    next_pc: 140,
                    kind: JitOpKind::IntBin1 {
                        op: JitBinOp::Div,
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        a: JitAddr::Fp(-27),
                        b: JitAddr::Fp(-54),
                    },
                },
            ],
        }],
    };
    engine.compile(&div_region).unwrap();
    let res2 = engine.execute(100, 1, fp, 100, &mut host).unwrap();
    assert_eq!(res2.kind, JitExitKind::Fallback);
    assert_eq!(res2.exit_pc, 120);
    assert_eq!(res2.steps, 1);
    assert_eq!(host.read_unchecked(-27, 27), H);
}

#[test]
fn jit_handles_indirect_alias_flush_and_reload() {
    if !is_supported() {
        return;
    }
    let mut engine = JitEngine::try_new().unwrap();

    // [FP-27] = 10; CopySmall([[FP-54]] <- [FP-81]); return [FP-27] + 1
    let region = JitRegion {
        entry_pc: 0,
        epoch: 2,
        blocks: vec![JitBlock {
            entry_pc: 0,
            ops: vec![
                JitOp {
                    pc: 0,
                    next_pc: 20,
                    kind: JitOpKind::Fill1 {
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        imm: 10,
                    },
                },
                JitOp {
                    pc: 20,
                    next_pc: 40,
                    kind: JitOpKind::CopySmall {
                        dst: JitAddr::IndFp(-54),
                        src: JitAddr::Fp(-81),
                        len: 27,
                    },
                },
                JitOp {
                    pc: 40,
                    next_pc: 60,
                    kind: JitOpKind::IntBin1 {
                        op: JitBinOp::Add,
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        a: JitAddr::Fp(-27),
                        b: JitAddr::Fp(-108),
                    },
                },
                JitOp {
                    pc: 60,
                    next_pc: 70,
                    kind: JitOpKind::Halt,
                },
            ],
        }],
    };
    engine.compile(&region).unwrap();

    let mut host = MockHost::new(-270, 12, true);
    host.write_unchecked(-54, 27, -27); // IndFp(-54) aliases Fp(-27)!
    host.write_unchecked(-81, 27, 99);
    host.write_unchecked(-108, 27, 1);

    let res = engine.execute(0, 2, 0, 100, &mut host).unwrap();
    assert_eq!(res.kind, JitExitKind::Halt);
    assert_eq!(host.read_unchecked(-27, 27), 100);
}

#[test]
fn jit_handles_quota_eviction_epoch_reclaim_and_setfp_jal_ret() {
    if !is_supported() {
        return;
    }
    let mut engine = JitEngine::try_new_with_limit(2).unwrap();
    assert_eq!(engine.max_regions(), 2);

    let mk_region = |entry_pc: i64, epoch: u64, imm: i64| JitRegion {
        entry_pc,
        epoch,
        blocks: vec![JitBlock {
            entry_pc,
            ops: vec![
                JitOp {
                    pc: entry_pc,
                    next_pc: entry_pc + 10,
                    kind: JitOpKind::Fill1 {
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        imm,
                    },
                },
                JitOp {
                    pc: entry_pc + 10,
                    next_pc: entry_pc + 20,
                    kind: JitOpKind::Halt,
                },
            ],
        }],
    };

    engine
        .compile_with_tier(&mk_region(0, 1, 11), JitTier::Baseline)
        .unwrap();
    assert_eq!(engine.compiled_tier(0, 1), Some(JitTier::Baseline));
    engine
        .compile_with_tier(&mk_region(0, 1, 11), JitTier::Optimized)
        .unwrap();
    assert_eq!(engine.compiled_tier(0, 1), Some(JitTier::Optimized));

    engine.compile(&mk_region(100, 1, 22)).unwrap();
    assert_eq!(engine.compiled_count(), 2);
    assert_eq!(engine.evictions(), 0);

    // Inserting a 3rd entry exceeds max_regions = 2 and resets RX pages cleanly.
    engine.compile(&mk_region(200, 1, 33)).unwrap();
    assert_eq!(engine.compiled_count(), 1);
    assert_eq!(engine.evictions(), 1);

    let mut host = MockHost::new(-270, 10, true);
    let res = engine.execute(200, 1, 0, 100, &mut host).unwrap();
    assert_eq!(res.kind, JitExitKind::Halt);
    assert_eq!(host.read_unchecked(-27, 27), 33);

    // Epoch bump reclaims prior modules cleanly.
    engine.compile(&mk_region(300, 2, 44)).unwrap();
    assert_eq!(engine.compiled_count(), 1);
    assert_eq!(engine.evictions(), 2);

    // Verify SetFp flushes old frame BEFORE switching FP, and Jal / indirect RET exit cleanly.
    let call_region = JitRegion {
        entry_pc: 400,
        epoch: 2,
        blocks: vec![JitBlock {
            entry_pc: 400,
            ops: vec![
                JitOp {
                    pc: 400,
                    next_pc: 420,
                    kind: JitOpKind::Fill1 {
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-27),
                        imm: 77,
                    },
                },
                JitOp {
                    pc: 420,
                    next_pc: 440,
                    kind: JitOpKind::SetFp {
                        frame: JitAddr::Fp(-54),
                    },
                },
            ],
        }],
    };
    let jal_region = JitRegion {
        entry_pc: 500,
        epoch: 2,
        blocks: vec![JitBlock {
            entry_pc: 500,
            ops: vec![JitOp {
                pc: 500,
                next_pc: 530,
                kind: JitOpKind::Jal {
                    dst: JitAddr::Fp(-27),
                    target: JitAddr::Abs(700),
                },
            }],
        }],
    };
    let ret_region = JitRegion {
        entry_pc: 600,
        epoch: 2,
        blocks: vec![JitBlock {
            entry_pc: 600,
            ops: vec![JitOp {
                pc: 600,
                next_pc: 620,
                kind: JitOpKind::Jmp {
                    target: JitAddr::IndFp(-27),
                },
            }],
        }],
    };
    engine.compile(&call_region).unwrap();
    host.write_unchecked(-54, 27, 0);
    let setfp_res = engine.execute(400, 2, 0, 100, &mut host).unwrap();
    assert_eq!(setfp_res.kind, JitExitKind::Branch);
    assert_eq!(setfp_res.exit_pc, 440);
    assert_eq!(setfp_res.fp, -54);
    assert_eq!(setfp_res.steps, 2);
    assert_eq!(host.read_unchecked(-27, 27), 77); // flushed to OLD frame (fp=0)!

    engine.compile(&jal_region).unwrap();
    let jal_res = engine.execute(500, 2, 0, 100, &mut host).unwrap();
    assert_eq!(jal_res.kind, JitExitKind::Branch);
    assert_eq!(jal_res.exit_pc, 700);
    assert_eq!(jal_res.steps, 1);
    assert_eq!(host.read_unchecked(-27, 27), 530);

    engine.compile(&ret_region).unwrap();
    let ret_res = engine.execute(600, 2, 0, 100, &mut host).unwrap();
    assert_eq!(ret_res.kind, JitExitKind::Branch);
    assert_eq!(ret_res.exit_pc, 530);
    assert_eq!(ret_res.steps, 1);
}

#[test]
fn jit_inline_mul_and_in_region_leaf_call_return_dispatch() {
    if !is_supported() {
        return;
    }
    let mut engine = JitEngine::try_new().unwrap();

    // 1. Verify inline MUL.27 across extreme boundaries (H, -H, H-1, H/2, half-integer edges).
    let mul_region = JitRegion {
        entry_pc: 0,
        epoch: 10,
        blocks: vec![JitBlock {
            entry_pc: 0,
            ops: vec![
                JitOp {
                    pc: 0,
                    next_pc: 20,
                    kind: JitOpKind::IntBin1 {
                        op: JitBinOp::Mul,
                        width: JitWidth::W27,
                        dst: JitAddr::Fp(-81),
                        a: JitAddr::Fp(-27),
                        b: JitAddr::Fp(-54),
                    },
                },
                JitOp {
                    pc: 20,
                    next_pc: 30,
                    kind: JitOpKind::Halt,
                },
            ],
        }],
    };
    engine.compile(&mul_region).unwrap();
    let edges = [
        0i64,
        1,
        -1,
        2,
        -2,
        H,
        -H,
        H - 1,
        -H + 1,
        H / 2,
        -(H / 2),
        H / 3,
        -(H / 3),
        2_761_445,
        -2_761_445,
    ];
    let mut host = MockHost::new(-270, 20, true);
    for &va in &edges {
        for &vb in &edges {
            host.write_unchecked(-27, 27, va);
            host.write_unchecked(-54, 27, vb);
            let res = engine.execute(0, 10, 0, 100, &mut host).unwrap();
            assert_eq!(res.kind, JitExitKind::Halt);
            let prod = i128::from(va) * i128::from(vb);
            let mut expected = (prod % i128::from(M)) as i64;
            if expected > H {
                expected -= M;
            } else if expected < -H {
                expected += M;
            }
            assert_eq!(host.read_unchecked(-81, 27), expected, "va={va} vb={vb}");
        }
    }

    // 2. Verify in-region SetFp -> Jal -> callee -> JMP [[FP+0]] -> SetFp back -> loop!
    // Main frame at fp=0: [0..27]=ret_slot_unused, [27..54]=sum, [54..81]=i, [81..108]=one.
    // Child frame at fp=135: [135..162]=ret_pc, [162..189]=arg_copy/out.
    // Global accumulator at Abs(216) receives return value across SetFp boundary.
    let leaf_region = JitRegion {
        entry_pc: 0,
        epoch: 11,
        blocks: vec![
            JitBlock {
                entry_pc: 0,
                ops: vec![
                    JitOp {
                        pc: 0,
                        next_pc: 20,
                        kind: JitOpKind::SetFp {
                            frame: JitAddr::Fp(135),
                        },
                    },
                    JitOp {
                        pc: 20,
                        next_pc: 40,
                        kind: JitOpKind::Jal {
                            dst: JitAddr::Fp(0),
                            target: JitAddr::Abs(200),
                        },
                    },
                ],
            },
            JitBlock {
                entry_pc: 40,
                ops: vec![
                    JitOp {
                        pc: 40,
                        next_pc: 60,
                        kind: JitOpKind::SetFp {
                            frame: JitAddr::Fp(-135),
                        },
                    },
                    JitOp {
                        pc: 60,
                        next_pc: 80,
                        kind: JitOpKind::IntBin1 {
                            op: JitBinOp::Add,
                            width: JitWidth::W27,
                            dst: JitAddr::Fp(27),
                            a: JitAddr::Fp(27),
                            b: JitAddr::Abs(216),
                        },
                    },
                    JitOp {
                        pc: 80,
                        next_pc: 100,
                        kind: JitOpKind::IntBin1 {
                            op: JitBinOp::Sub,
                            width: JitWidth::W27,
                            dst: JitAddr::Fp(54),
                            a: JitAddr::Fp(54),
                            b: JitAddr::Fp(81),
                        },
                    },
                    JitOp {
                        pc: 100,
                        next_pc: 120,
                        kind: JitOpKind::BrCmp {
                            width: JitWidth::W27,
                            a: JitAddr::Fp(54),
                            b: JitAddr::Fp(108),
                            targets: [JitAddr::Abs(120), JitAddr::Abs(120), JitAddr::Abs(0)],
                        },
                    },
                ],
            },
            JitBlock {
                entry_pc: 200,
                ops: vec![
                    JitOp {
                        pc: 200,
                        next_pc: 220,
                        kind: JitOpKind::IntBin1 {
                            op: JitBinOp::Add,
                            width: JitWidth::W27,
                            dst: JitAddr::Abs(216),
                            a: JitAddr::Abs(216),
                            b: JitAddr::Abs(243),
                        },
                    },
                    JitOp {
                        pc: 220,
                        next_pc: 240,
                        kind: JitOpKind::Jmp {
                            target: JitAddr::IndFp(0),
                        },
                    },
                ],
            },
        ],
    };
    engine.compile(&leaf_region).unwrap();

    let mut host2 = MockHost::new(0, 12, true);
    host2.write_unchecked(27, 27, 0);
    host2.write_unchecked(54, 27, 5);
    host2.write_unchecked(81, 27, 1);
    host2.write_unchecked(108, 27, 0);
    host2.write_unchecked(216, 27, 0);
    host2.write_unchecked(243, 27, 2);

    // 5 iterations * 8 ops/iter = 40 steps, exiting at pc=120 without ever leaving JIT!
    let res = engine.execute(0, 11, 0, 10_000, &mut host2).unwrap();
    assert_eq!(res.kind, JitExitKind::Branch);
    assert_eq!(res.exit_pc, 120);
    assert_eq!(res.fp, 0);
    assert_eq!(res.steps, 40);
    assert_eq!(host2.read_unchecked(27, 27), 2 + 4 + 6 + 8 + 10);

    // 3. Indirect return miss (corrupted return PC outside ret_targets) falls back to Branch(target).
    let miss_region = JitRegion {
        entry_pc: 500,
        epoch: 12,
        blocks: vec![
            JitBlock {
                entry_pc: 500,
                ops: vec![JitOp {
                    pc: 500,
                    next_pc: 520,
                    kind: JitOpKind::Jal {
                        dst: JitAddr::Fp(0),
                        target: JitAddr::Abs(540),
                    },
                }],
            },
            JitBlock {
                entry_pc: 520,
                ops: vec![JitOp {
                    pc: 520,
                    next_pc: 530,
                    kind: JitOpKind::Halt,
                }],
            },
            JitBlock {
                entry_pc: 540,
                ops: vec![
                    JitOp {
                        pc: 540,
                        next_pc: 560,
                        kind: JitOpKind::Fill1 {
                            width: JitWidth::W27,
                            dst: JitAddr::Fp(0),
                            imm: 999,
                        },
                    },
                    JitOp {
                        pc: 560,
                        next_pc: 580,
                        kind: JitOpKind::Jmp {
                            target: JitAddr::IndFp(0),
                        },
                    },
                ],
            },
        ],
    };
    engine.compile(&miss_region).unwrap();
    let res_miss = engine.execute(500, 12, 0, 100, &mut host2).unwrap();
    assert_eq!(res_miss.kind, JitExitKind::Branch);
    assert_eq!(res_miss.exit_pc, 999);
    assert_eq!(res_miss.steps, 3);
}
