use std::collections::HashSet;

use crate::core::{H, decode_balanced_int};
use crate::memory::AccessKind;

use super::Vm;

/// A single frame recovered from the ATI v1 call stack (`[FP+0]` return PC, `[FP+27]` caller FP).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BacktraceFrame {
    /// Architectural PC (`fault.pc` for frame 0, or saved return address `[FP+0]` for callers).
    pub pc: i64,
    /// Address used for symbol/source resolution (`fault.pc` for frame 0, or `ret_pc - 1` for callers).
    pub sym_pc: i64,
    /// Frame pointer active during this frame.
    pub fp: i64,
}

impl Vm {
    fn read_word27_inspect(&self, addr: i128) -> Option<i64> {
        let trits = self.inspect_memory(addr, 27).ok()?;
        let val = decode_balanced_int(&trits).ok()?;
        i64::try_from(val).ok()
    }

    /// Walks ATI v1 call frames for controller `controller_idx`, starting at `fault.pc` (or current PC).
    pub fn controller_backtrace(
        &self,
        controller_idx: usize,
        max_frames: usize,
    ) -> Vec<BacktraceFrame> {
        let Some(ctrl) = self.controllers.get(controller_idx) else {
            return Vec::new();
        };
        if max_frames == 0 {
            return Vec::new();
        }
        let start_pc = ctrl.fault().map_or(ctrl.pc(), |f| f.pc);
        let mut cur_fp = ctrl.fp();
        let mut frames = Vec::new();
        frames.push(BacktraceFrame {
            pc: start_pc,
            sym_pc: start_pc,
            fp: cur_fp,
        });

        let mut visited: HashSet<(i64, i64)> = HashSet::new();
        visited.insert((cur_fp, start_pc));

        while frames.len() < max_frames {
            let Some(ret_pc) = self.read_word27_inspect(i128::from(cur_fp)) else {
                break;
            };
            let Some(caller_fp) = self.read_word27_inspect(i128::from(cur_fp) + 27) else {
                break;
            };
            if ret_pc == -H || caller_fp == -H {
                break;
            }
            let call_sym_pc = if ret_pc > -H { ret_pc - 1 } else { ret_pc };
            if self
                .memory
                .check_range(i128::from(call_sym_pc), 1, AccessKind::Exec)
                .is_err()
            {
                break;
            }
            if self.inspect_memory(i128::from(caller_fp), 27).is_err() {
                break;
            }
            if !visited.insert((caller_fp, ret_pc)) {
                break;
            }
            frames.push(BacktraceFrame {
                pc: ret_pc,
                sym_pc: call_sym_pc,
                fp: caller_fp,
            });
            cur_fp = caller_fp;
        }

        frames
    }

    /// Resolves `pc` when it points inside any currently mapped `.dyna` image segment.
    ///
    /// Returns `(library_label, Some((nearest_export, offset)))`, or `(library_label, None)`
    /// if no export precedes `pc` within the matched segment.
    pub fn resolve_dyna_pc(&self, pc: i64) -> Option<(String, Option<(String, i64)>)> {
        let pc_i128 = i128::from(pc);
        for lib in self.dyna_libs.values() {
            let matched_seg = lib
                .seg_ranges
                .iter()
                .enumerate()
                .find(|&(_, &(start, len))| {
                    let s = i128::from(start);
                    pc_i128 >= s && pc_i128 < s + i128::from(len)
                });
            let Some((seg_idx, _)) = matched_seg else {
                continue;
            };
            let lib_label = lib
                .key
                .strip_prefix("vm-dyna:")
                .unwrap_or(&lib.key)
                .to_string();
            let mut best: Option<(&str, i64)> = None;
            for exp in lib.exports.values() {
                if exp.seg_idx as usize != seg_idx {
                    continue;
                }
                let exp_abs = lib.seg_ranges[seg_idx].0 + exp.offset;
                if exp_abs <= pc {
                    let off = pc - exp_abs;
                    if best.is_none_or(|(_, best_off)| off < best_off) {
                        best = Some((exp.name.as_str(), off));
                    }
                }
            }
            return Some((lib_label, best.map(|(n, o)| (n.to_string(), o))));
        }
        None
    }
}
