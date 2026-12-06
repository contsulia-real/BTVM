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
