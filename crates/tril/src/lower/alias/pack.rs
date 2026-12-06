use super::super::*;

/// Computes backward liveness & interference across CFG blocks for dead compiler temp slots,
/// packing non-interfering temp slots into overlapping stack offsets.
pub(in crate::lower) fn pack_temp_slots(
    func: &mut MirFunc,
    types: &TypeRegistry,
    temp_locals: &HashSet<LocalId>,
    addr_taken_temps: &HashSet<LocalId>,
) {
    let n_locals = func.locals.len();
    let mut reusable = vec![false; n_locals];
    let mut fixed_locals_trits = 0i64;
    let mut packable_ids = Vec::new();

    for local in &mut func.locals {
        let w = i64::from(types.width_trits(local.ty));
        let is_reusable =
            w > 0 && temp_locals.contains(&local.id) && !addr_taken_temps.contains(&local.id);
        if is_reusable {
            reusable[local.id.0] = true;
            packable_ids.push((w, local.id));
        } else {
            fixed_locals_trits += w;
            local.fp_neg_offset = fixed_locals_trits;
        }
    }

    if packable_ids.is_empty() {
        func.locals_trits = fixed_locals_trits;
        return;
    }

    let add_read = |p: Place, uses: &mut Vec<usize>| match p.root {
        PlaceRoot::Local(lid) | PlaceRoot::IndirectLocal(lid) if reusable[lid.0] => {
            uses.push(lid.0);
        }
        _ => {}
    };
    let add_write =
        |dst: Place, force_partial: bool, uses: &mut Vec<usize>, defs: &mut Vec<usize>| {
            if let PlaceRoot::IndirectLocal(lid) = dst.root {
                if reusable[lid.0] {
                    uses.push(lid.0);
                }
                return;
            }
            if let PlaceRoot::Local(lid) = dst.root
                && reusable[lid.0]
            {
                let full_w = types.width_trits(func.locals[lid.0].ty);
                let dst_w = types.width_trits(dst.ty);
                let is_full =
                    !force_partial && dst.offset_trits == 0 && dst_w == full_w && dst_w > 0;
                defs.push(lid.0);
                if !is_full {
                    uses.push(lid.0);
                }
            }
        };

    let collect_stmt_io = |stmt: &MirStmt| -> (Vec<usize>, Vec<usize>) {
        let mut uses = Vec::new();
        let mut defs = Vec::new();

        match stmt {
            MirStmt::LifetimeStart(lid) => {
                if reusable[lid.0] {
                    defs.push(lid.0);
                }
            }
            MirStmt::SourceLine(_) => {}
            MirStmt::AddrOf { dst, src } => {
                add_read(*src, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::PtrOffset {
                dst, ptr, count, ..
            } => {
                add_read(*ptr, &mut uses);
                add_read(*count, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::AsmBlock { touched_places, .. } => {
                for &p in touched_places {
                    add_read(p, &mut uses);
                    add_write(p, true, &mut uses, &mut defs);
                }
            }
            MirStmt::BoundsCheck { index, .. } => add_read(*index, &mut uses),
            MirStmt::DynamicBoundsCheck { index, len } => {
                add_read(*index, &mut uses);
                add_read(*len, &mut uses);
            }
            MirStmt::CopyDynamic {
                dst_addr,
                src_addr,
                len_trits,
            } => {
                for p in [dst_addr, src_addr, len_trits] {
                    add_read(*p, &mut uses);
                }
            }
            MirStmt::SysMemMap {
                sys_buf,
                dst_addr,
                dst_status,
                len_trits,
            } => {
                add_read(*len_trits, &mut uses);
                for p in [sys_buf, dst_addr, dst_status] {
                    add_write(*p, false, &mut uses, &mut defs);
                }
            }
            MirStmt::SysMemUnmap {
                sys_buf,
                addr,
                len_trits,
            }
            | MirStmt::StderrWriteAndTrap {
                sys_buf,
                data_addr: addr,
                len: len_trits,
                ..
            } => {
                add_read(*addr, &mut uses);
                add_read(*len_trits, &mut uses);
                add_write(*sys_buf, false, &mut uses, &mut defs);
            }
            MirStmt::ConstString { dst, .. }
            | MirStmt::VtableAddr { dst, .. }
            | MirStmt::FuncAddr { dst, .. } => add_write(*dst, false, &mut uses, &mut defs),
            MirStmt::DynamicIndexAddr {
                dst_ptr,
                data_addr,
                index,
                ..
            } => {
                add_read(*data_addr, &mut uses);
                add_read(*index, &mut uses);
                add_write(*dst_ptr, false, &mut uses, &mut defs);
            }
            MirStmt::IndexAddr {
                dst_ptr,
                base,
                index,
                ..
            } => {
                add_read(*base, &mut uses);
                add_read(*index, &mut uses);
                add_write(*dst_ptr, false, &mut uses, &mut defs);
            }
            MirStmt::ConstInt { dst, .. }
            | MirStmt::ConstTrit { dst, .. }
            | MirStmt::ConstBool { dst, .. }
            | MirStmt::ConstFloat { dst, .. }
            | MirStmt::VecFillConstInt { dst, .. }
            | MirStmt::VecFillConstTrit { dst, .. }
            | MirStmt::VecFillConstBool { dst, .. } => add_write(*dst, false, &mut uses, &mut defs),
            MirStmt::ZeroRange { dst, .. } => add_write(*dst, true, &mut uses, &mut defs),
            MirStmt::Copy { dst, src }
            | MirStmt::WidenInt { dst, src }
            | MirStmt::NarrowInt { dst, src }
            | MirStmt::IntToFloat { dst, src }
            | MirStmt::FloatToInt { dst, src }
            | MirStmt::FloatCvt { dst, src }
            | MirStmt::BoolToTrit { dst, src }
            | MirStmt::Unary { dst, src, .. }
            | MirStmt::VecRepeatCopy { dst, elem: src, .. }
            | MirStmt::VecUnary { dst, src, .. }
            | MirStmt::VecSum { dst, src, .. } => {
                add_read(*src, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::ListSum {
                dst,
                data_addr,
                len,
                ..
            } => {
                add_read(*data_addr, &mut uses);
                add_read(*len, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::Cmp3 { dst, lhs, rhs }
            | MirStmt::Binary { dst, lhs, rhs, .. }
            | MirStmt::VecBinary { dst, lhs, rhs, .. }
            | MirStmt::VecDot { dst, lhs, rhs, .. } => {
                add_read(*lhs, &mut uses);
                add_read(*rhs, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::VecTDot {
                dst,
                int_vec,
                trit_vec,
                ..
            } => {
                add_read(*int_vec, &mut uses);
                add_read(*trit_vec, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::VecSelect3 {
                dst,
                mask,
                neg,
                zero,
                pos,
                ..
            } => {
                add_read(*mask, &mut uses);
                add_read(*neg, &mut uses);
                add_read(*zero, &mut uses);
                add_read(*pos, &mut uses);
                add_write(*dst, false, &mut uses, &mut defs);
            }
            MirStmt::IfaceCall {
                dst,
                receiver,
                args,
                ..
            }
            | MirStmt::ClosureCall {
                dst,
                callee: receiver,
                args,
                ..
            } => {
                add_read(*receiver, &mut uses);
                for a in args {
                    match a {
                        CallArg::ByValue(p) | CallArg::ByAddr(p) => add_read(*p, &mut uses),
                    }
                }
                if let Some(d) = dst {
                    add_write(*d, false, &mut uses, &mut defs);
                }
            }
            MirStmt::Call { dst, args, .. } => {
                for a in args {
                    match a {
                        CallArg::ByValue(p) | CallArg::ByAddr(p) => add_read(*p, &mut uses),
                    }
                }
                if let Some(d) = dst {
                    add_write(*d, false, &mut uses, &mut defs);
                }
            }
        }
        (uses, defs)
    };

    let collect_term_uses = |term: &MirTerm| -> Vec<usize> {
        let mut uses = Vec::new();
        let mut add = |p: Place| match p.root {
            PlaceRoot::Local(lid) | PlaceRoot::IndirectLocal(lid) if reusable[lid.0] => {
                uses.push(lid.0);
            }
            _ => {}
        };
        match term {
            MirTerm::BranchBool { cond, .. } => add(*cond),
            MirTerm::BranchTrit { scrutinee, .. } => add(*scrutinee),
            MirTerm::BranchCmp { lhs, rhs, .. } => {
                add(*lhs);
                add(*rhs);
            }
            MirTerm::BranchSign { src, .. } => add(*src),
            MirTerm::Goto(_) | MirTerm::Return => {}
        }
        uses
    };

    let n_blocks = func.blocks.len();
    let mut live_in: Vec<HashSet<usize>> = vec![HashSet::new(); n_blocks];
    let mut live_out: Vec<HashSet<usize>> = vec![HashSet::new(); n_blocks];

    loop {
        let mut changed = false;
        for b in (0..n_blocks).rev() {
            let mut out_set = HashSet::new();
            match &func.blocks[b].term {
                MirTerm::Goto(s) => out_set.extend(&live_in[s.0]),
                MirTerm::BranchBool {
                    true_bb, false_bb, ..
                } => {
                    out_set.extend(&live_in[true_bb.0]);
                    out_set.extend(&live_in[false_bb.0]);
                }
                MirTerm::BranchTrit {
                    neg_bb,
                    zero_bb,
                    pos_bb,
                    ..
                } => {
                    out_set.extend(&live_in[neg_bb.0]);
                    out_set.extend(&live_in[zero_bb.0]);
                    out_set.extend(&live_in[pos_bb.0]);
                }
                MirTerm::BranchCmp {
                    lt_bb,
                    eq_bb,
                    gt_bb,
                    ..
                }
                | MirTerm::BranchSign {
                    lt_bb,
                    eq_bb,
                    gt_bb,
                    ..
                } => {
                    out_set.extend(&live_in[lt_bb.0]);
                    out_set.extend(&live_in[eq_bb.0]);
                    out_set.extend(&live_in[gt_bb.0]);
                }
                MirTerm::Return => {}
            }

            let mut cur = out_set.clone();
            for u in collect_term_uses(&func.blocks[b].term) {
                cur.insert(u);
            }
            for stmt in func.blocks[b].stmts.iter().rev() {
                let (uses, defs) = collect_stmt_io(stmt);
                for d in defs {
                    cur.remove(&d);
                }
                for u in uses {
                    cur.insert(u);
                }
            }

            if cur != live_in[b] || out_set != live_out[b] {
                live_in[b] = cur;
                live_out[b] = out_set;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut interfere: Vec<HashSet<usize>> = vec![HashSet::new(); n_locals];
    let add_pair = |interfere: &mut [HashSet<usize>], a: usize, b: usize| {
        if a != b {
            interfere[a].insert(b);
            interfere[b].insert(a);
        }
    };
    let add_clique = |interfere: &mut [HashSet<usize>], set: &HashSet<usize>| {
        let items: Vec<usize> = set.iter().copied().collect();
        for i in 0..items.len() {
            for j in (i + 1)..items.len() {
                add_pair(interfere, items[i], items[j]);
            }
        }
    };

    for b in 0..n_blocks {
        let mut live = live_out[b].clone();
        add_clique(&mut interfere, &live);
        for u in collect_term_uses(&func.blocks[b].term) {
            live.insert(u);
        }
        add_clique(&mut interfere, &live);

        for stmt in func.blocks[b].stmts.iter().rev() {
            let (uses, defs) = collect_stmt_io(stmt);
            for i in 0..defs.len() {
                let d = defs[i];
                for &x in &live {
                    add_pair(&mut interfere, d, x);
                }
                for &u in &uses {
                    add_pair(&mut interfere, d, u);
                }
                for &d2 in &defs[(i + 1)..] {
                    add_pair(&mut interfere, d, d2);
                }
            }
            for d in defs {
                live.remove(&d);
            }
            for u in uses {
                live.insert(u);
            }
            add_clique(&mut interfere, &live);
        }
    }

    // Place wider temp slots first, breaking ties by LocalId for determinism.
    packable_ids.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));
    let mut placed: Vec<(usize, i64, i64)> = Vec::with_capacity(packable_ids.len());
    let mut max_temp_end = 0i64;

    for (w, lid) in packable_ids {
        let mut forbidden: Vec<(i64, i64)> = placed
            .iter()
            .filter(|(other_id, _, _)| interfere[lid.0].contains(other_id))
            .map(|&(_, s, e)| (s, e))
            .collect();
        forbidden.sort_unstable();

        let mut start = 0i64;
        for (fs, fe) in forbidden {
            if start + w <= fs {
                break;
            }
            if start < fe {
                start = fe;
            }
        }
        let end = start + w;
        placed.push((lid.0, start, end));
        func.locals[lid.0].fp_neg_offset = fixed_locals_trits + end;
        max_temp_end = max_temp_end.max(end);
    }

    func.locals_trits = fixed_locals_trits + max_temp_end;
}
