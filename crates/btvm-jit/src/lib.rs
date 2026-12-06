//! Cranelift-backed Tier-1 JIT engine exposing 100% Safe Rust APIs to `btvm`.

mod compile;
mod compile_ops;
pub mod ir;
mod slots;
#[cfg(test)]
mod tests;
mod trampoline;

use std::collections::HashMap;

use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::FunctionBuilderContext;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::default_libcall_names;

use compile::{CompiledRegion, compile_region};
use ir::{JitExitKind, JitHost, JitRegion, JitRunResult, JitTier};
use trampoline::{JitCtx, vtable_for};

pub const DEFAULT_MAX_REGIONS: usize = 256;

pub fn host_arch() -> &'static str {
    std::env::consts::ARCH
}

pub fn is_supported() -> bool {
    matches!(host_arch(), "x86_64" | "aarch64")
}

struct CompiledEntry {
    compiled: CompiledRegion,
    tier: JitTier,
}

fn build_jit_module(opt_level: &str) -> Result<JITModule, String> {
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", opt_level)
        .map_err(|e| format!("cranelift flag error: {e}"))?;
    let isa_builder = cranelift_native::builder()
        .map_err(|msg| format!("host architecture unsupported for JIT: {msg}"))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| format!("cranelift isa finish error: {e}"))?;
    let builder = JITBuilder::with_isa(isa, default_libcall_names());
    Ok(JITModule::new(builder))
}

/// Bounded two-tier Cranelift JIT compiler (`Baseline` `"none"` + `Optimized` `"speed"`).
pub struct JitEngine {
    tier1: Option<JITModule>,
    tier2: Option<JITModule>,
    fb_ctx: FunctionBuilderContext,
    regions: HashMap<i64, CompiledEntry>,
    max_regions: usize,
    active_epoch: u64,
    evictions: u64,
}

impl JitEngine {
    /// Initializes a native Cranelift JIT engine with the default region cache quota.
    pub fn try_new() -> Result<Self, String> {
        Self::try_new_with_limit(DEFAULT_MAX_REGIONS)
    }

    /// Initializes a native Cranelift JIT engine bounded to `max_regions` cached entries.
    pub fn try_new_with_limit(max_regions: usize) -> Result<Self, String> {
        cranelift_native::builder()
            .map_err(|msg| format!("host architecture unsupported for JIT: {msg}"))?;
        Ok(Self {
            tier1: None,
            tier2: None,
            fb_ctx: FunctionBuilderContext::new(),
            regions: HashMap::new(),
            max_regions: max_regions.max(1),
            active_epoch: 0,
            evictions: 0,
        })
    }

    pub fn compiled_count(&self) -> usize {
        self.regions.len()
    }

    pub fn max_regions(&self) -> usize {
        self.max_regions
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    pub fn has_compiled(&self, entry_pc: i64, epoch: u64) -> bool {
        self.compiled_tier(entry_pc, epoch).is_some()
    }

    pub fn compiled_tier(&self, entry_pc: i64, epoch: u64) -> Option<JitTier> {
        self.regions
            .get(&entry_pc)
            .filter(|e| e.compiled.epoch == epoch)
            .map(|e| e.tier)
    }

    fn reset_modules(&mut self) -> Result<(), String> {
        self.regions.clear();
        self.tier1 = None;
        self.tier2 = None;
        self.evictions += 1;
        Ok(())
    }

    pub fn compile(&mut self, region: &JitRegion) -> Result<(), String> {
        self.compile_with_tier(region, JitTier::Optimized)
    }

    pub fn compile_with_tier(&mut self, region: &JitRegion, tier: JitTier) -> Result<(), String> {
        if !self.regions.is_empty() && region.epoch != self.active_epoch {
            self.reset_modules()?;
        }
        if self
            .regions
            .get(&region.entry_pc)
            .is_some_and(|e| e.compiled.epoch == region.epoch && e.tier >= tier)
        {
            return Ok(());
        }
        if self.regions.len() >= self.max_regions && !self.regions.contains_key(&region.entry_pc) {
            self.reset_modules()?;
        }
        let module = match tier {
            JitTier::Baseline => {
                if self.tier1.is_none() {
                    self.tier1 = Some(build_jit_module("none")?);
                }
                self.tier1.as_mut().unwrap()
            }
            JitTier::Optimized => {
                if self.tier2.is_none() {
                    self.tier2 = Some(build_jit_module("speed")?);
                }
                self.tier2.as_mut().unwrap()
            }
        };
        let compiled = compile_region(module, region, &mut self.fb_ctx)?;
        self.active_epoch = region.epoch;
        self.regions
            .insert(region.entry_pc, CompiledEntry { compiled, tier });
        Ok(())
    }

    /// Executes the compiled region starting at `entry_pc` if present and matching `epoch`.
    pub fn execute<H: JitHost>(
        &self,
        entry_pc: i64,
        epoch: u64,
        fp: i64,
        step_budget: u64,
        host: &mut H,
    ) -> Option<JitRunResult> {
        let entry = self.regions.get(&entry_pc)?;
        if entry.compiled.epoch != epoch {
            return None;
        }
        let vt = vtable_for::<H>();
        let mut ctx = JitCtx {
            host_ptr: (host as *mut H).cast::<()>(),
            vtable: &vt as *const _,
            out_pc: entry_pc,
            out_fp: fp,
            out_steps: 0,
            out_kind: JitExitKind::Fallback as u8,
        };
        // SAFETY: `entry.compiled.ptr` was generated by `compile_region` with signature
        // `extern "C" fn(*mut JitCtx, i64, u64)` matching `JitCtx` and valid finalized RX memory
        // owned by `self.tier1` / `self.tier2` for the lifetime of `self`.
        unsafe {
            let f: unsafe extern "C" fn(*mut JitCtx, i64, u64) =
                core::mem::transmute(entry.compiled.ptr);
            f(&mut ctx as *mut JitCtx, fp, step_budget);
        }
        Some(JitRunResult {
            kind: JitExitKind::from_u8(ctx.out_kind),
            exit_pc: ctx.out_pc,
            fp: ctx.out_fp,
            steps: ctx.out_steps,
        })
    }
}
