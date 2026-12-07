//! Cranelift SSA IR lowering for multi-block `JitRegion`s with register-promoted `W27` slots.

use std::collections::HashMap;
use std::mem::offset_of;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{F64, I8, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, InstBuilder, MemFlagsData, SigRef, Signature, StackSlot, StackSlotData,
    StackSlotKind, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::JITModule;
use cranelift_module::{Linkage, Module};

use crate::compile_ops::emit_op;
use crate::ir::{H, JitAddr, JitExitKind, JitOpKind, JitRegion, JitWidth, M};
use crate::slots::{AliasCheck, SlotKey, SlotPlan};
use crate::trampoline::{HostVtable, JitCtx};

pub(crate) struct CompiledRegion {
    pub epoch: u64,
    pub ptr: *const u8,
}

// SAFETY: Compiled machine code in `JITModule` is immutable once finalized and safe to share across
// calls executed with an exclusive `&mut JitCtx` on the owning controller/VM.
unsafe impl Send for CompiledRegion {}
// SAFETY: Compiled code bytes are read-only RX pages owned by `JitEngine`.
unsafe impl Sync for CompiledRegion {}

pub(crate) struct LowerCtx<'a, 'b> {
    pub builder: FunctionBuilder<'a>,
    pub slots: &'b SlotPlan,
    pub region: &'b JitRegion,
    pub ctx_val: Value,
    pub vtable_val: Value,
    pub fp_var: Variable,
    pub steps_var: Variable,
    pub budget_val: Value,
    pub slot_vars: Vec<Variable>,
    pub ok_slot: StackSlot,
    pub block_map: HashMap<i64, usize>,
    pub cl_blocks: Vec<Block>,
    pub ret_targets: Vec<(i64, usize)>,
    pub ptr_ty: cranelift_codegen::ir::Type,
    pub call_conv: CallConv,
    exit_flush_bb: Option<Block>,
    exit_noflush_bb: Option<Block>,
    sigs: HashMap<&'static str, SigRef>,
}

impl<'a, 'b> LowerCtx<'a, 'b> {
    pub fn iconst64(&mut self, v: i64) -> Value {
        self.builder.ins().iconst(I64, v)
    }

    pub fn iconst8(&mut self, v: i64) -> Value {
        self.builder.ins().iconst(I8, v)
    }

    fn import_sig(
        &mut self,
        key: &'static str,
        params: &[cranelift_codegen::ir::Type],
        ret: Option<cranelift_codegen::ir::Type>,
    ) -> SigRef {
        if let Some(&sig) = self.sigs.get(key) {
            return sig;
        }
        let mut s = Signature::new(self.call_conv);
        for &p in params {
            s.params.push(AbiParam::new(p));
        }
        if let Some(r) = ret {
            s.returns.push(AbiParam::new(r));
        }
        let sig_ref = self.builder.import_signature(s);
        self.sigs.insert(key, sig_ref);
        sig_ref
    }

    pub fn call_vtable(
        &mut self,
        key: &'static str,
        offset: usize,
        params: &[cranelift_codegen::ir::Type],
        ret: Option<cranelift_codegen::ir::Type>,
        args: &[Value],
    ) -> Option<Value> {
        let sig = self.import_sig(key, params, ret);
        let fn_ptr = self.builder.ins().load(
            self.ptr_ty,
            MemFlagsData::trusted(),
            self.vtable_val,
            offset as i32,
        );
        let inst = self.builder.ins().call_indirect(sig, fn_ptr, args);
        ret.map(|_| self.builder.inst_results(inst)[0])
    }

    pub fn slot_addr_val(&mut self, key: SlotKey) -> Value {
        match key {
            SlotKey::Abs(a) => self.iconst64(a),
            SlotKey::Fp(off) => {
                let fp = self.builder.use_var(self.fp_var);
                self.builder.ins().iadd_imm_s(fp, off)
            }
        }
    }

    pub fn emit_flush_slots(&mut self) {
        for idx in 0..self.slots.slots.len() {
            let slot = self.slots.slots[idx];
            if !slot.written {
                continue;
            }
            let addr = self.slot_addr_val(slot.key);
            let val = self.builder.use_var(self.slot_vars[idx]);
            let w8 = self.iconst8(27);
            let args = [self.ctx_val, addr, w8, val];
            self.call_vtable(
                "write_unchecked",
                offset_of!(HostVtable, write_unchecked),
                &[self.ptr_ty, I64, I8, I64],
                None,
                &args,
            );
        }
    }

    pub fn emit_reload_slots(&mut self) {
        for idx in 0..self.slots.slots.len() {
            let slot = self.slots.slots[idx];
            let addr = self.slot_addr_val(slot.key);
            let w8 = self.iconst8(27);
            let args = [self.ctx_val, addr, w8];
            let val = self
                .call_vtable(
                    "read_unchecked",
                    offset_of!(HostVtable, read_unchecked),
                    &[self.ptr_ty, I64, I8],
                    Some(I64),
                    &args,
                )
                .unwrap();
            self.builder.def_var(self.slot_vars[idx], val);
        }
    }

    fn get_or_create_exit_bb(&mut self, flush: bool) -> Block {
        let slot = if flush {
            &mut self.exit_flush_bb
        } else {
            &mut self.exit_noflush_bb
        };
        if let Some(bb) = *slot {
            return bb;
        }
        let bb = self.builder.create_block();
        self.builder.append_block_param(bb, I8);
        self.builder.append_block_param(bb, I64);
        *slot = Some(bb);
        bb
    }

    pub fn emit_exit(&mut self, kind: JitExitKind, exit_pc: Value, flush: bool) {
        let target_bb = self.get_or_create_exit_bb(flush);
        let kind_v = self.iconst8(kind as i64);
        self.builder
            .ins()
            .jump(target_bb, &[kind_v.into(), exit_pc.into()]);
    }

    fn emit_exit_stub(&mut self, bb: Block, flush: bool) {
        self.builder.switch_to_block(bb);
        let kind_v = self.builder.block_params(bb)[0];
        let exit_pc = self.builder.block_params(bb)[1];
        if flush {
            self.emit_flush_slots();
        }
        let fp = self.builder.use_var(self.fp_var);
        let steps = self.builder.use_var(self.steps_var);
        self.builder.ins().store(
            MemFlagsData::trusted(),
            exit_pc,
            self.ctx_val,
            offset_of!(JitCtx, out_pc) as i32,
        );
        self.builder.ins().store(
            MemFlagsData::trusted(),
            fp,
            self.ctx_val,
            offset_of!(JitCtx, out_fp) as i32,
        );
        self.builder.ins().store(
            MemFlagsData::trusted(),
            steps,
            self.ctx_val,
            offset_of!(JitCtx, out_steps) as i32,
        );
        self.builder.ins().store(
            MemFlagsData::trusted(),
            kind_v,
            self.ctx_val,
            offset_of!(JitCtx, out_kind) as i32,
        );
        self.builder.ins().return_(&[]);
    }

    pub fn check_address_bounds(&mut self, addr: Value, on_fail_pc: i64) {
        let neg_h = self.iconst64(-H);
        let pos_h = self.iconst64(H);
        let too_low = self.builder.ins().icmp(IntCC::SignedLessThan, addr, neg_h);
        let too_high = self
            .builder
            .ins()
            .icmp(IntCC::SignedGreaterThan, addr, pos_h);
        let bad = self.builder.ins().bor(too_low, too_high);
        let fail_bb = self.builder.create_block();
        let ok_bb = self.builder.create_block();
        self.builder.ins().brif(bad, fail_bb, &[], ok_bb, &[]);

        self.builder.switch_to_block(fail_bb);
        self.builder.seal_block(fail_bb);
        let pc_val = self.iconst64(on_fail_pc);
        self.emit_exit(JitExitKind::Fallback, pc_val, true);

        self.builder.switch_to_block(ok_bb);
        self.builder.seal_block(ok_bb);
    }

    pub fn host_read_checked(&mut self, addr: Value, width: u8, on_fail_pc: i64) -> Value {
        let ok_ptr = self.builder.ins().stack_addr(self.ptr_ty, self.ok_slot, 0);
        let w8 = self.iconst8(i64::from(width));
        let args = [self.ctx_val, addr, w8, ok_ptr];
        let val = self
            .call_vtable(
                "read_checked",
                offset_of!(HostVtable, read_checked),
                &[self.ptr_ty, I64, I8, self.ptr_ty],
                Some(I64),
                &args,
            )
            .unwrap();
        let ok = self
            .builder
            .ins()
            .load(I8, MemFlagsData::trusted(), ok_ptr, 0);
        let zero = self.iconst8(0);
        let failed = self.builder.ins().icmp(IntCC::Equal, ok, zero);
        let fail_bb = self.builder.create_block();
        let ok_bb = self.builder.create_block();
        self.builder.ins().brif(failed, fail_bb, &[], ok_bb, &[]);

        self.builder.switch_to_block(fail_bb);
        self.builder.seal_block(fail_bb);
        let pc_val = self.iconst64(on_fail_pc);
        self.emit_exit(JitExitKind::Fallback, pc_val, true);

        self.builder.switch_to_block(ok_bb);
        self.builder.seal_block(ok_bb);
        val
    }

    /// Computes whether `[addr, addr + len)` overlaps the selected promoted bounds.
    pub fn build_overlap_cond_kind(
        &mut self,
        addr: Value,
        len: i64,
        kind: AliasCheck,
    ) -> Option<Value> {
        let check_abs = matches!(kind, AliasCheck::CheckAbs | AliasCheck::CheckBoth);
        let check_fp = matches!(kind, AliasCheck::CheckFp | AliasCheck::CheckBoth);
        if !check_abs && !check_fp {
            return None;
        }
        let end = self.builder.ins().iadd_imm_s(addr, len);
        let mut cond: Option<Value> = None;

        if check_abs && let Some((abs_min, abs_span)) = self.slots.abs_bounds {
            let abs_lo = self.iconst64(abs_min);
            let abs_hi = self.iconst64(abs_min + abs_span);
            let c1 = self.builder.ins().icmp(IntCC::SignedLessThan, addr, abs_hi);
            let c2 = self.builder.ins().icmp(IntCC::SignedLessThan, abs_lo, end);
            cond = Some(self.builder.ins().band(c1, c2));
        }
        if check_fp && let Some((fp_min, fp_span)) = self.slots.fp_bounds {
            let fp = self.builder.use_var(self.fp_var);
            let fp_lo = self.builder.ins().iadd_imm_s(fp, fp_min);
            let fp_hi = self.builder.ins().iadd_imm_s(fp_lo, fp_span);
            let c1 = self.builder.ins().icmp(IntCC::SignedLessThan, addr, fp_hi);
            let c2 = self.builder.ins().icmp(IntCC::SignedLessThan, fp_lo, end);
            let ov_fp = self.builder.ins().band(c1, c2);
            cond = Some(match cond {
                Some(prev) => self.builder.ins().bor(prev, ov_fp),
                None => ov_fp,
            });
        }
        cond
    }

    pub fn emit_read_alias_flush(&mut self, raw_addr: JitAddr, addr_v: Value, len: i64) {
        match self.slots.alias_check_kind(raw_addr, len, false) {
            AliasCheck::None => {}
            AliasCheck::Always => self.emit_flush_slots(),
            kind => {
                if let Some(ov) = self.build_overlap_cond_kind(addr_v, len, kind) {
                    let flush_bb = self.builder.create_block();
                    let cont_bb = self.builder.create_block();
                    self.builder.ins().brif(ov, flush_bb, &[], cont_bb, &[]);
                    self.builder.switch_to_block(flush_bb);
                    self.builder.seal_block(flush_bb);
                    self.emit_flush_slots();
                    self.builder.ins().jump(cont_bb, &[]);
                    self.builder.switch_to_block(cont_bb);
                    self.builder.seal_block(cont_bb);
                }
            }
        }
    }

    pub fn resolve_addr(&mut self, addr: JitAddr, on_fail_pc: i64) -> Value {
        match addr {
            JitAddr::Abs(a) => self.iconst64(a),
            JitAddr::Fp(off) => {
                let fp = self.builder.use_var(self.fp_var);
                let ptr = self.builder.ins().iadd_imm_s(fp, off);
                self.check_address_bounds(ptr, on_fail_pc);
                ptr
            }
            JitAddr::IndAbs(ptr) => {
                if let Some(idx) = self.slots.get(JitAddr::Abs(ptr)) {
                    return self.builder.use_var(self.slot_vars[idx]);
                }
                let ptr_v = self.iconst64(ptr);
                self.emit_read_alias_flush(JitAddr::Abs(ptr), ptr_v, 27);
                self.host_read_checked(ptr_v, 27, on_fail_pc)
            }
            JitAddr::IndFp(off) => {
                if let Some(idx) = self.slots.get(JitAddr::Fp(off)) {
                    return self.builder.use_var(self.slot_vars[idx]);
                }
                let fp = self.builder.use_var(self.fp_var);
                let ptr_v = self.builder.ins().iadd_imm_s(fp, off);
                self.check_address_bounds(ptr_v, on_fail_pc);
                self.emit_read_alias_flush(JitAddr::Fp(off), ptr_v, 27);
                self.host_read_checked(ptr_v, 27, on_fail_pc)
            }
        }
    }

    pub fn read_operand(&mut self, addr: JitAddr, width: JitWidth, on_fail_pc: i64) -> Value {
        if width == JitWidth::W27
            && let Some(idx) = self.slots.get(addr)
        {
            return self.builder.use_var(self.slot_vars[idx]);
        }
        let addr_v = self.resolve_addr(addr, on_fail_pc);
        self.emit_read_alias_flush(addr, addr_v, width.trits());
        self.host_read_checked(addr_v, width as u8, on_fail_pc)
    }

    pub fn wrap_balanced(&mut self, val: Value, width: JitWidth) -> Value {
        let h = self.iconst64(width.half_bound());
        let nh = self.iconst64(-width.half_bound());
        let m = self.iconst64(width.modulus());
        let gt_h = self.builder.ins().icmp(IntCC::SignedGreaterThan, val, h);
        let sub_m = self.builder.ins().isub(val, m);
        let s1 = self.builder.ins().select(gt_h, sub_m, val);
        let lt_nh = self.builder.ins().icmp(IntCC::SignedLessThan, val, nh);
        let add_m = self.builder.ins().iadd(s1, m);
        self.builder.ins().select(lt_nh, add_m, s1)
    }

    pub fn mul_mod(&mut self, a: Value, b: Value, width: JitWidth) -> Value {
        if width == JitWidth::W27 {
            let fa = self.builder.ins().fcvt_from_sint(F64, a);
            let fb = self.builder.ins().fcvt_from_sint(F64, b);
            let prod_f = self.builder.ins().fmul(fa, fb);
            let inv_m = self.builder.ins().f64const(1.0_f64 / (M as f64));
            let qf = self.builder.ins().fmul(prod_f, inv_m);
            let qf_round = self.builder.ins().nearest(qf);
            let q = self.builder.ins().fcvt_to_sint_sat(I64, qf_round);
            let ab = self.builder.ins().imul(a, b);
            let vm = self.iconst64(M);
            let qm = self.builder.ins().imul(q, vm);
            let rem = self.builder.ins().isub(ab, qm);
            self.wrap_balanced(rem, JitWidth::W27)
        } else {
            let w8 = self.iconst8(width.trits());
            let args = [a, b, w8];
            self.call_vtable(
                "mul_mod_width",
                offset_of!(HostVtable, mul_mod_width),
                &[I64, I64, I8],
                Some(I64),
                &args,
            )
            .unwrap()
        }
    }

    pub fn emit_step_inc(&mut self) {
        let cur = self.builder.use_var(self.steps_var);
        let next = self.builder.ins().iadd_imm_s(cur, 1);
        self.builder.def_var(self.steps_var, next);
    }

    pub fn emit_jump_target(
        &mut self,
        target: JitAddr,
        current_bb_idx: usize,
        op_pc: i64,
        direct_target: Option<i64>,
    ) {
        if let Some(tpc) = direct_target
            && let Some(&target_idx) = self.block_map.get(&tpc)
        {
            let cl_target = self.cl_blocks[target_idx];
            if target_idx <= current_bb_idx {
                let steps = self.builder.use_var(self.steps_var);
                let hit = self.builder.ins().icmp(
                    IntCC::UnsignedGreaterThanOrEqual,
                    steps,
                    self.budget_val,
                );
                let yield_bb = self.builder.create_block();
                self.builder.ins().brif(hit, yield_bb, &[], cl_target, &[]);
                self.builder.switch_to_block(yield_bb);
                self.builder.seal_block(yield_bb);
                let tpc_v = self.iconst64(tpc);
                self.emit_exit(JitExitKind::StepBudget, tpc_v, true);
            } else {
                self.builder.ins().jump(cl_target, &[]);
            }
            return;
        }
        if matches!(target, JitAddr::Abs(_))
            && let JitAddr::Abs(tpc) = target
        {
            let tpc_v = self.iconst64(tpc);
            self.emit_exit(JitExitKind::Branch, tpc_v, true);
            return;
        }
        // Fp/indirect jump target (e.g. function return `JMP [[FP+ret]]`):
        // check against known in-region `Jal` return targets before falling back to `Branch`.
        let t = self.resolve_addr(target, op_pc);
        self.check_address_bounds(t, op_pc);
        self.emit_step_inc();
        for idx_ret in 0..self.ret_targets.len() {
            let (ret_pc, target_idx) = self.ret_targets[idx_ret];
            let expected_v = self.iconst64(ret_pc);
            let is_match = self.builder.ins().icmp(IntCC::Equal, t, expected_v);
            let hit_bb = self.builder.create_block();
            let miss_bb = self.builder.create_block();
            self.builder.ins().brif(is_match, hit_bb, &[], miss_bb, &[]);

            self.builder.switch_to_block(hit_bb);
            self.builder.seal_block(hit_bb);
            let cl_target = self.cl_blocks[target_idx];
            let steps = self.builder.use_var(self.steps_var);
            let budget_hit =
                self.builder
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, steps, self.budget_val);
            let yield_bb = self.builder.create_block();
            self.builder
                .ins()
                .brif(budget_hit, yield_bb, &[], cl_target, &[]);
            self.builder.switch_to_block(yield_bb);
            self.builder.seal_block(yield_bb);
            let ret_pc_v = self.iconst64(ret_pc);
            self.emit_exit(JitExitKind::StepBudget, ret_pc_v, true);

            self.builder.switch_to_block(miss_bb);
            self.builder.seal_block(miss_bb);
        }
        self.emit_exit(JitExitKind::Branch, t, true);
    }
}

pub(crate) fn compile_region(
    module: &mut JITModule,
    region: &JitRegion,
    fb_ctx: &mut FunctionBuilderContext,
) -> Result<CompiledRegion, String> {
    if region.blocks.is_empty() {
        return Err("empty JIT region".into());
    }
    let slots = SlotPlan::analyze(region);
    let target_cfg = module.target_config();
    let ptr_ty = target_cfg.pointer_type();
    let call_conv = target_cfg.default_call_conv;

    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty)); // ctx: *mut JitCtx
    sig.params.push(AbiParam::new(I64)); // fp: i64
    sig.params.push(AbiParam::new(I64)); // step_budget: u64

    let name = format!("btvm_r_{}_{}", region.entry_pc, region.epoch);
    let func_id = module
        .declare_function(&name, Linkage::Local, &sig)
        .map_err(|e| format!("declare_function: {e}"))?;

    let mut ctx = module.make_context();
    ctx.func.signature = sig;

    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, fb_ctx);
        let entry_bb = builder.create_block();
        builder.append_block_params_for_function_params(entry_bb);
        builder.switch_to_block(entry_bb);

        let ctx_val = builder.block_params(entry_bb)[0];
        let fp_param = builder.block_params(entry_bb)[1];
        let budget_val = builder.block_params(entry_bb)[2];
        let vtable_val = builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            ctx_val,
            offset_of!(JitCtx, vtable) as i32,
        );

        let fp_var = builder.declare_var(I64);
        builder.def_var(fp_var, fp_param);
        let steps_var = builder.declare_var(I64);
        let zero64 = builder.ins().iconst(I64, 0);
        builder.def_var(steps_var, zero64);

        let mut slot_vars = Vec::with_capacity(slots.slots.len());
        for _ in 0..slots.slots.len() {
            let v = builder.declare_var(I64);
            builder.def_var(v, zero64);
            slot_vars.push(v);
        }

        let ok_slot =
            builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));

        let mut block_map = HashMap::with_capacity(region.blocks.len());
        let mut cl_blocks = Vec::with_capacity(region.blocks.len());
        for (idx, bb) in region.blocks.iter().enumerate() {
            block_map.insert(bb.entry_pc, idx);
            cl_blocks.push(builder.create_block());
        }
        let mut ret_targets = Vec::new();
        for bb in &region.blocks {
            for op in &bb.ops {
                if matches!(op.kind, JitOpKind::Jal { .. })
                    && let Some(&target_idx) = block_map.get(&op.next_pc)
                    && !ret_targets.iter().any(|&(pc, _)| pc == op.next_pc)
                {
                    ret_targets.push((op.next_pc, target_idx));
                    if ret_targets.len() >= 4 {
                        break;
                    }
                }
            }
            if ret_targets.len() >= 4 {
                break;
            }
        }

        let mut lctx = LowerCtx {
            builder,
            slots: &slots,
            region,
            ctx_val,
            vtable_val,
            fp_var,
            steps_var,
            budget_val,
            slot_vars,
            ok_slot,
            block_map,
            cl_blocks,
            ret_targets,
            ptr_ty,
            call_conv,
            exit_flush_bb: None,
            exit_noflush_bb: None,
            sigs: HashMap::new(),
        };

        emit_entry_checks(&mut lctx);

        // Load promoted slots before entering block 0.
        lctx.emit_reload_slots();
        let bb0 = lctx.cl_blocks[0];
        lctx.builder.ins().jump(bb0, &[]);

        for idx in 0..region.blocks.len() {
            let cl_bb = lctx.cl_blocks[idx];
            lctx.builder.switch_to_block(cl_bb);
            let mut terminated = false;
            for op in &region.blocks[idx].ops {
                if emit_op(&mut lctx, idx, *op) {
                    terminated = true;
                    break;
                }
            }
            if !terminated {
                let fall_pc = region.blocks[idx]
                    .ops
                    .last()
                    .map_or(region.entry_pc, |o| o.next_pc);
                if let Some(&next_idx) = lctx.block_map.get(&fall_pc) {
                    let target_bb = lctx.cl_blocks[next_idx];
                    if next_idx <= idx {
                        let steps = lctx.builder.use_var(lctx.steps_var);
                        let hit = lctx.builder.ins().icmp(
                            IntCC::UnsignedGreaterThanOrEqual,
                            steps,
                            lctx.budget_val,
                        );
                        let yield_bb = lctx.builder.create_block();
                        lctx.builder.ins().brif(hit, yield_bb, &[], target_bb, &[]);
                        lctx.builder.switch_to_block(yield_bb);
                        lctx.builder.seal_block(yield_bb);
                        let pc_v = lctx.iconst64(fall_pc);
                        lctx.emit_exit(JitExitKind::StepBudget, pc_v, true);
                    } else {
                        lctx.builder.ins().jump(target_bb, &[]);
                    }
                } else {
                    let pc_v = lctx.iconst64(fall_pc);
                    lctx.emit_exit(JitExitKind::Branch, pc_v, true);
                }
            }
        }

        if let Some(bb) = lctx.exit_flush_bb {
            lctx.emit_exit_stub(bb, true);
        }
        if let Some(bb) = lctx.exit_noflush_bb {
            lctx.emit_exit_stub(bb, false);
        }

        lctx.builder.seal_all_blocks();
        lctx.builder.finalize(target_cfg);
    }

    module
        .define_function(func_id, &mut ctx)
        .map_err(|e| format!("define_function: {e}"))?;
    module.clear_context(&mut ctx);
    module
        .finalize_definitions()
        .map_err(|e| format!("finalize_definitions: {e}"))?;

    let ptr = module.get_finalized_function(func_id);
    Ok(CompiledRegion {
        epoch: region.epoch,
        ptr,
    })
}

fn emit_entry_checks(lctx: &mut LowerCtx<'_, '_>) {
    let entry_pc = lctx.region.entry_pc;
    if let Some((abs_min, abs_span)) = lctx.slots.abs_bounds {
        let s = lctx.iconst64(abs_min);
        let len = lctx.iconst64(abs_span);
        let w = lctx.iconst8(i64::from(lctx.slots.abs_needs_write));
        let args = [lctx.ctx_val, s, len, w];
        let ok = lctx
            .call_vtable(
                "check_region_rw",
                offset_of!(HostVtable, check_region_rw),
                &[lctx.ptr_ty, I64, I64, I8],
                Some(I8),
                &args,
            )
            .unwrap();
        let z = lctx.iconst8(0);
        let fail = lctx.builder.ins().icmp(IntCC::Equal, ok, z);
        let fail_bb = lctx.builder.create_block();
        let next_bb = lctx.builder.create_block();
        lctx.builder.ins().brif(fail, fail_bb, &[], next_bb, &[]);
        lctx.builder.switch_to_block(fail_bb);
        lctx.builder.seal_block(fail_bb);
        let pc_v = lctx.iconst64(entry_pc);
        lctx.emit_exit(JitExitKind::Fallback, pc_v, false);
        lctx.builder.switch_to_block(next_bb);
        lctx.builder.seal_block(next_bb);
    }

    if let Some((fp_min, fp_span)) = lctx.slots.fp_bounds {
        let fp = lctx.builder.use_var(lctx.fp_var);
        let fp_lo = lctx.builder.ins().iadd_imm_s(fp, fp_min);
        let fp_last = lctx.builder.ins().iadd_imm_s(fp_lo, fp_span - 1);
        let neg_h = lctx.iconst64(-H);
        let pos_h = lctx.iconst64(H);
        let c1 = lctx.builder.ins().icmp(IntCC::SignedLessThan, fp_lo, neg_h);
        let c2 = lctx
            .builder
            .ins()
            .icmp(IntCC::SignedGreaterThan, fp_last, pos_h);
        let mut bad = lctx.builder.ins().bor(c1, c2);

        if let Some((abs_min, abs_span)) = lctx.slots.abs_bounds {
            let fp_hi = lctx.builder.ins().iadd_imm_s(fp_lo, fp_span);
            let abs_lo = lctx.iconst64(abs_min);
            let abs_hi = lctx.iconst64(abs_min + abs_span);
            let o1 = lctx
                .builder
                .ins()
                .icmp(IntCC::SignedLessThan, fp_lo, abs_hi);
            let o2 = lctx
                .builder
                .ins()
                .icmp(IntCC::SignedLessThan, abs_lo, fp_hi);
            let ov = lctx.builder.ins().band(o1, o2);
            bad = lctx.builder.ins().bor(bad, ov);
        }

        let range_fail_bb = lctx.builder.create_block();
        let check_rw_bb = lctx.builder.create_block();
        lctx.builder
            .ins()
            .brif(bad, range_fail_bb, &[], check_rw_bb, &[]);

        lctx.builder.switch_to_block(range_fail_bb);
        lctx.builder.seal_block(range_fail_bb);
        let pc_v = lctx.iconst64(entry_pc);
        lctx.emit_exit(JitExitKind::Fallback, pc_v, false);

        lctx.builder.switch_to_block(check_rw_bb);
        lctx.builder.seal_block(check_rw_bb);

        let len = lctx.iconst64(fp_span);
        let w = lctx.iconst8(i64::from(lctx.slots.fp_needs_write));
        let args = [lctx.ctx_val, fp_lo, len, w];
        let ok = lctx
            .call_vtable(
                "check_region_rw",
                offset_of!(HostVtable, check_region_rw),
                &[lctx.ptr_ty, I64, I64, I8],
                Some(I8),
                &args,
            )
            .unwrap();
        let z = lctx.iconst8(0);
        let fail = lctx.builder.ins().icmp(IntCC::Equal, ok, z);
        let fail_bb = lctx.builder.create_block();
        let next_bb = lctx.builder.create_block();
        lctx.builder.ins().brif(fail, fail_bb, &[], next_bb, &[]);
        lctx.builder.switch_to_block(fail_bb);
        lctx.builder.seal_block(fail_bb);
        let pc_v = lctx.iconst64(entry_pc);
        lctx.emit_exit(JitExitKind::Fallback, pc_v, false);
        lctx.builder.switch_to_block(next_bb);
        lctx.builder.seal_block(next_bb);
    }
}
