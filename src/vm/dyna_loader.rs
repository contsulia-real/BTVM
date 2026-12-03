use crate::core::{Width, encode_balanced_i64};
use crate::dyna::DynaImage;
use crate::host::SysError;
use crate::memory::AccessKind;
use crate::pkg_meta::{DynaImport, DynaNeed, VersionReq};
use crate::tef::{TefError, TefProgram};

use super::dyna_rt::{LoadedDynaLib, unmap_seg_ranges};
use super::{ExecState, Vm};

fn map_sys_err(ctx: &str, err: SysError) -> TefError {
    TefError::DynamicLink(format!("{ctx}: {err}"))
}

impl Vm {
    fn resolve_symbol_checked(
        &self,
        handle: i64,
        symbol: &str,
        expected_abi: i64,
    ) -> Result<i64, TefError> {
        let lib = self
            .dyna_libs
            .get(&handle)
            .ok_or_else(|| TefError::DynamicLink(format!("invalid dyna handle {handle}")))?;
        let exp = lib.exports.get(symbol).ok_or_else(|| {
            TefError::DynamicLink(format!(
                "missing exported symbol '{}' in '{}' ({})",
                symbol,
                lib.key,
                SysError::Enoent
            ))
        })?;
        if expected_abi != 0 && exp.abi_fingerprint != expected_abi {
            return Err(TefError::DynamicLink(format!(
                "ABI mismatch for '{}' in '{}': expected {}, found {} ({})",
                symbol,
                lib.key,
                expected_abi,
                exp.abi_fingerprint,
                SysError::Einval
            )));
        }
        let (seg_start, _) = lib.seg_ranges[exp.seg_idx as usize];
        let abs_addr = seg_start + exp.offset;
        if self
            .memory
            .check_range(i128::from(abs_addr), 1, AccessKind::Exec)
            .is_err()
            && self
                .memory
                .check_range(i128::from(abs_addr), 1, AccessKind::Read)
                .is_err()
        {
            return Err(TefError::DynamicLink(format!(
                "exported symbol '{}' in '{}' points to non-accessible address {abs_addr}",
                symbol, lib.key
            )));
        }
        Ok(abs_addr)
    }

    fn patch_import_slot_addr(&mut self, slot_addr: i64, target_addr: i64) -> Result<(), TefError> {
        let memory = Self::exclusive(&mut self.memory);
        memory
            .check_range(i128::from(slot_addr), 27, AccessKind::Write)
            .map_err(|e| {
                TefError::DynamicLink(format!("unwritable IAT/GOT slot {slot_addr}: {e}"))
            })?;
        let memory = Self::exclusive(&mut self.memory);
        memory
            .write_int_unchecked(slot_addr, Width::W27, target_addr)
            .map_err(|_| {
                TefError::DynamicLink(format!("target address {target_addr} out of 27T range"))
            })
    }

    pub(super) fn load_dyna_from_bytes_and_key(
        &mut self,
        canon_key: String,
        bytes: &[u8],
    ) -> Result<i64, TefError> {
        let image = DynaImage::from_bytes(bytes).map_err(|e| {
            TefError::DynamicLink(format!("invalid .dyna image '{canon_key}': {e}"))
        })?;
        let total_span = image.validate().map_err(|e| {
            TefError::DynamicLink(format!("invalid .dyna layout '{canon_key}': {e}"))
        })?;

        if !self.opening_dyna_keys.insert(canon_key.clone()) {
            return Err(TefError::DynamicLink(format!(
                "circular dynamic library dependency involving '{}'",
                image.meta.name
            )));
        }

        let res = (|| -> Result<i64, TefError> {
            let mut dep_handles = Vec::with_capacity(image.dyna_needs.len());
            for sub_need in &image.dyna_needs {
                let h = self.resolve_and_load_need(sub_need)?;
                dep_handles.push(h);
            }

            let (lib_base, seg_ranges) = self
                .map_and_relocate_dyna(&image, total_span)
                .map_err(|e| map_sys_err(&format!("failed to map '{}'", image.meta.name), e))?;

            for imp in &image.dyna_imports {
                let dep_h = dep_handles[imp.need_idx as usize];
                let target_addr =
                    self.resolve_symbol_checked(dep_h, &imp.symbol, imp.abi_fingerprint)?;
                let slot_addr = seg_ranges[imp.slot_seg_idx as usize].0 + imp.slot_offset;
                if let Err(err) = self.patch_import_slot_addr(slot_addr, target_addr) {
                    unmap_seg_ranges(self, &seg_ranges);
                    return Err(err);
                }
            }

            if let Some(init) = image.init {
                let init_seg = &image.segments[init.seg_idx as usize];
                let init_abs = lib_base + init_seg.rel_addr + init.offset;
                if let Err(err) = self.run_dyna_hook_serial(0, init_abs) {
                    unmap_seg_ranges(self, &seg_ranges);
                    return Err(map_sys_err(
                        &format!("init hook failed for '{}'", image.meta.name),
                        err,
                    ));
                }
            }

            let fini_abs = image.fini.map(|f| {
                let fseg = &image.segments[f.seg_idx as usize];
                lib_base + fseg.rel_addr + f.offset
            });
            let exports = image
                .exports
                .into_iter()
                .map(|e| (e.name.clone(), e))
                .collect();

            let handle = self.next_dyna_handle;
            if handle > crate::core::H - 1 {
                unmap_seg_ranges(self, &seg_ranges);
                return Err(TefError::DynamicLink(
                    "dynamic handle space exhausted".into(),
                ));
            }
            self.next_dyna_handle += 1;
            self.dyna_by_key.insert(canon_key.clone(), handle);
            self.dyna_libs.insert(
                handle,
                LoadedDynaLib {
                    key: canon_key.clone(),
                    base_addr: lib_base,
                    total_span,
                    seg_ranges,
                    exports,
                    fini_abs,
                    refcount: 1,
                    deferred_close: false,
                },
            );
            self.dyna_load_order.push(handle);
            let _ = encode_balanced_i64(handle, 27);
            Ok(handle)
        })();

        self.opening_dyna_keys.remove(&canon_key);
        res
    }

    pub(super) fn resolve_and_load_need(&mut self, need: &DynaNeed) -> Result<i64, TefError> {
        let req = VersionReq::parse(&need.version_req).map_err(TefError::DynamicLink)?;
        let (_host_key, bytes) = self.host.resolve_dyna_need(need).map_err(|e| {
            map_sys_err(
                &format!("cannot resolve '{}@{}'", need.name, need.version_req),
                e,
            )
        })?;
        let image = DynaImage::from_bytes(&bytes)
            .map_err(|e| TefError::DynamicLink(format!("invalid .dyna '{}': {e}", need.name)))?;
        if image.meta.name != need.name {
            return Err(TefError::DynamicLink(format!(
                "dynamic library name mismatch: expected '{}', found '{}'",
                need.name, image.meta.name
            )));
        }
        if !req.matches(&image.meta.version) {
            return Err(TefError::DynamicLink(format!(
                "version mismatch for '{}': required {}, found {}",
                need.name, need.version_req, image.meta.version
            )));
        }
        let actual_hash = if image.meta.content_hash.is_zero() {
            image.compute_content_hash().map_err(|e| {
                TefError::DynamicLink(format!("hash error for '{}': {e}", need.name))
            })?
        } else {
            let computed = image.compute_content_hash().map_err(|e| {
                TefError::DynamicLink(format!("hash error for '{}': {e}", need.name))
            })?;
            if computed != image.meta.content_hash {
                return Err(TefError::DynamicLink(format!(
                    "content SHA-256 verification failed for '{}@{}'",
                    image.meta.name, image.meta.version
                )));
            }
            image.meta.content_hash
        };

        let canon_key = format!(
            "vm-dyna:{}@{}#{}",
            image.meta.name,
            image.meta.version,
            actual_hash.short_hex()
        );
        if let Some(&handle) = self.dyna_by_key.get(&canon_key)
            && let Some(lib) = self.dyna_libs.get_mut(&handle)
            && !lib.deferred_close
        {
            lib.refcount += 1;
            return Ok(handle);
        }

        self.load_dyna_from_bytes_and_key(canon_key, &bytes)
    }

    pub fn link_program_dyna(&mut self, program: &TefProgram) -> Result<(), TefError> {
        if program.dyna_needs.is_empty() && program.dyna_imports.is_empty() {
            return Ok(());
        }
        let mut need_handles = Vec::with_capacity(program.dyna_needs.len());
        for need in &program.dyna_needs {
            need_handles.push(self.resolve_and_load_need(need)?);
        }
        for DynaImport {
            need_idx,
            symbol,
            abi_fingerprint,
            slot_seg_idx,
            slot_offset,
        } in &program.dyna_imports
        {
            let handle = need_handles[*need_idx as usize];
            let target_addr = self.resolve_symbol_checked(handle, symbol, *abi_fingerprint)?;
            let seg = &program.segments[*slot_seg_idx as usize];
            let slot_addr = seg.address + *slot_offset;
            self.patch_import_slot_addr(slot_addr, target_addr)?;
        }
        Ok(())
    }

    pub(super) fn run_dyna_fini_all(&mut self) {
        if self.dyna_fini_ran || self.exec_state() != ExecState::Halted {
            return;
        }
        self.dyna_fini_ran = true;
        let order: Vec<i64> = self.dyna_load_order.iter().rev().copied().collect();
        for handle in order {
            if self.dyna_libs.contains_key(&handle) {
                self.unload_dyna_handle(handle, Some(0));
            }
        }
    }
}
