use std::collections::{HashSet, VecDeque};

use crate::mir::*;

use super::{stmt_may_trap_or_call, term_succs, trackable, visit_stmt_places, visit_term_places};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct LiveRanges {
    intervals: Vec<(i64, i64)>,
}

impl LiveRanges {
    #[cfg(test)]
    pub(super) fn from_locals(
        locals: impl IntoIterator<Item = LocalId>,
        addr_taken: &HashSet<LocalId>,
        ranges: &[(i64, i64)],
    ) -> Self {
        let mut out = Self::default();
        for id in locals {
            out.add_local(id, addr_taken, ranges);
        }
        out
    }

    pub(super) fn add_range(&mut self, mut start: i64, mut end: i64) {
        if start >= end {
            return;
        }
        let mut merged = Vec::with_capacity(self.intervals.len() + 1);
        let mut inserted = false;
        for &(s, e) in &self.intervals {
            if e < start {
                merged.push((s, e));
            } else if end < s {
                if !inserted {
                    merged.push((start, end));
                    inserted = true;
                }
                merged.push((s, e));
            } else {
                start = start.min(s);
                end = end.max(e);
            }
        }
        if !inserted {
            merged.push((start, end));
        }
        self.intervals = merged;
    }

    pub(super) fn remove_range(&mut self, start: i64, end: i64) {
        if start >= end || self.intervals.is_empty() {
            return;
        }
        let mut next = Vec::with_capacity(self.intervals.len() + 1);
        for &(s, e) in &self.intervals {
            if e <= start || s >= end {
                next.push((s, e));
            } else {
                if s < start {
                    next.push((s, start));
                }
                if e > end {
                    next.push((end, e));
                }
            }
        }
        self.intervals = next;
    }

    pub(super) fn overlaps(&self, start: i64, end: i64) -> bool {
        if start >= end {
            return false;
        }
        self.intervals.iter().any(|&(s, e)| s < end && start < e)
    }

    pub(super) fn overlaps_local(&self, id: LocalId, ranges: &[(i64, i64)]) -> bool {
        let (start, end) = ranges[id.0];
        self.overlaps(start, end)
    }

    pub(super) fn add_local(
        &mut self,
        id: LocalId,
        addr_taken: &HashSet<LocalId>,
        ranges: &[(i64, i64)],
    ) {
        if !addr_taken.contains(&id) {
            let (start, end) = ranges[id.0];
            self.add_range(start, end);
        }
    }

    pub(super) fn add_all_trackable(
        &mut self,
        addr_taken: &HashSet<LocalId>,
        ranges: &[(i64, i64)],
    ) {
        for (idx, &(start, end)) in ranges.iter().enumerate() {
            if !addr_taken.contains(&LocalId(idx)) {
                self.add_range(start, end);
            }
        }
    }

    pub(super) fn extend_from(&mut self, other: &Self) {
        for &(s, e) in &other.intervals {
            self.add_range(s, e);
        }
    }
}

pub(super) fn add_term_reads(
    term: &MirTerm,
    live: &mut LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) {
    visit_term_places(term, |p| match p.root {
        PlaceRoot::Local(id) | PlaceRoot::IndirectLocal(id) => {
            live.add_local(id, addr_taken, ranges);
        }
        _ => {}
    });
}

pub(super) fn transfer_stmt_liveness(
    stmt: &MirStmt,
    live: &mut LiveRanges,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) {
    if matches!(stmt, MirStmt::AsmBlock { .. }) {
        live.add_all_trackable(addr_taken, ranges);
        return;
    }
    if stmt_may_trap_or_call(stmt) {
        // Trapping/call points preserve prior values only up to the trap, or stay conservative.
        live.add_all_trackable(addr_taken, ranges);
        return;
    }
    // Remove covered trackable writes BEFORE adding reads of this statement (e.g. `x = x + 1`).
    visit_stmt_places(stmt, |p, is_write| {
        if is_write {
            if let Some(wid) = trackable(p, addr_taken) {
                let (w_start, w_end) = ranges[wid.0];
                live.remove_range(w_start, w_end);
            }
        }
    });
    visit_stmt_places(stmt, |p, is_write| {
        let read_id = match p.root {
            PlaceRoot::Local(id) if !is_write => Some(id),
            PlaceRoot::IndirectLocal(id) => Some(id),
            _ => None,
        };
        if let Some(rid) = read_id {
            live.add_local(rid, addr_taken, ranges);
        }
    });
}

pub(super) fn compute_live_out(
    func: &MirFunc,
    addr_taken: &HashSet<LocalId>,
    ranges: &[(i64, i64)],
) -> Vec<LiveRanges> {
    let n = func.blocks.len();
    let mut live_in: Vec<LiveRanges> = vec![LiveRanges::default(); n];
    let mut live_out: Vec<LiveRanges> = vec![LiveRanges::default(); n];
    let mut preds = vec![Vec::new(); n];
    for (idx, bb) in func.blocks.iter().enumerate() {
        for s in term_succs(&bb.term) {
            preds[s].push(idx);
        }
    }

    let mut queue = VecDeque::new();
    let mut in_queue = vec![false; n];
    for idx in (0..n).rev() {
        queue.push_back(idx);
        in_queue[idx] = true;
    }

    while let Some(idx) = queue.pop_front() {
        in_queue[idx] = false;
        let mut out = LiveRanges::default();
        for s in term_succs(&func.blocks[idx].term) {
            out.extend_from(&live_in[s]);
        }
        let mut in_set = out.clone();
        add_term_reads(&func.blocks[idx].term, &mut in_set, addr_taken, ranges);
        for stmt in func.blocks[idx].stmts.iter().rev() {
            transfer_stmt_liveness(stmt, &mut in_set, addr_taken, ranges);
        }
        live_out[idx] = out;
        if in_set != live_in[idx] {
            live_in[idx] = in_set;
            for &p in &preds[idx] {
                if !in_queue[p] {
                    in_queue[p] = true;
                    queue.push_back(p);
                }
            }
        }
    }
    live_out
}
