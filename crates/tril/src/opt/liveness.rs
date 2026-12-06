use std::collections::VecDeque;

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
        addr_taken: &[bool],
        ranges: &[(i64, i64)],
    ) -> Self {
        let mut out = Self::default();
        for id in locals {
            out.add_local(id, addr_taken, ranges);
        }
        out
    }

    pub(super) fn all_trackable(addr_taken: &[bool], ranges: &[(i64, i64)]) -> Self {
        let mut raw: Vec<(i64, i64)> = ranges
            .iter()
            .enumerate()
            .filter_map(|(idx, &(start, end))| {
                (!addr_taken[idx] && start < end).then_some((start, end))
            })
            .collect();
        raw.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(raw.len());
        for (start, end) in raw {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        Self { intervals: merged }
    }

    pub(super) fn add_range(&mut self, mut start: i64, mut end: i64) {
        if start >= end {
            return;
        }
        let first = self.intervals.partition_point(|&(_, e)| e < start);
        let mut last = first;
        while last < self.intervals.len() && self.intervals[last].0 <= end {
            start = start.min(self.intervals[last].0);
            end = end.max(self.intervals[last].1);
            last += 1;
        }
        if first == last {
            self.intervals.insert(first, (start, end));
        } else {
            self.intervals[first] = (start, end);
            if last > first + 1 {
                self.intervals.drain(first + 1..last);
            }
        }
    }

    pub(super) fn remove_range(&mut self, start: i64, end: i64) {
        if start >= end || self.intervals.is_empty() {
            return;
        }
        let first = self.intervals.partition_point(|&(_, e)| e <= start);
        if first == self.intervals.len() || self.intervals[first].0 >= end {
            return;
        }
        let mut last = first;
        while last < self.intervals.len() && self.intervals[last].0 < end {
            last += 1;
        }
        let (left_s, _left_e) = self.intervals[first];
        let (_right_s, right_e) = self.intervals[last - 1];
        let left_keep = left_s < start;
        let right_keep = right_e > end;
        if left_keep && right_keep && first == last - 1 {
            self.intervals[first] = (left_s, start);
            self.intervals.insert(first + 1, (end, right_e));
            return;
        }
        let rem_start = first + usize::from(left_keep);
        let rem_end = last - usize::from(right_keep);
        if left_keep {
            self.intervals[first] = (left_s, start);
        }
        if right_keep {
            self.intervals[last - 1] = (end, right_e);
        }
        if rem_start < rem_end {
            self.intervals.drain(rem_start..rem_end);
        }
    }

    pub(super) fn overlaps(&self, start: i64, end: i64) -> bool {
        if start >= end || self.intervals.is_empty() {
            return false;
        }
        if self.intervals.len() <= 8 {
            return self.intervals.iter().any(|&(s, e)| s < end && start < e);
        }
        let idx = self.intervals.partition_point(|&(_, e)| e <= start);
        idx < self.intervals.len() && self.intervals[idx].0 < end
    }

    pub(super) fn overlaps_local(&self, id: LocalId, ranges: &[(i64, i64)]) -> bool {
        let (start, end) = ranges[id.0];
        self.overlaps(start, end)
    }

    pub(super) fn add_local(&mut self, id: LocalId, addr_taken: &[bool], ranges: &[(i64, i64)]) {
        if !addr_taken[id.0] {
            let (start, end) = ranges[id.0];
            self.add_range(start, end);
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
    addr_taken: &[bool],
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
    addr_taken: &[bool],
    all_trackable: &LiveRanges,
    ranges: &[(i64, i64)],
) {
    if matches!(stmt, MirStmt::AsmBlock { .. }) || stmt_may_trap_or_call(stmt) {
        live.clone_from(all_trackable);
        return;
    }
    // Remove covered trackable writes BEFORE adding reads of this statement (e.g. `x = x + 1`).
    visit_stmt_places(stmt, |p, is_write| {
        if is_write && let Some(wid) = trackable(p, addr_taken) {
            let (w_start, w_end) = ranges[wid.0];
            live.remove_range(w_start, w_end);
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
    addr_taken: &[bool],
    all_trackable: &LiveRanges,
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
            transfer_stmt_liveness(stmt, &mut in_set, addr_taken, all_trackable, ranges);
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
