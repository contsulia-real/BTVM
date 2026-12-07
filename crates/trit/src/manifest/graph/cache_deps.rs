//! Cached compilation of path `lib` (`.tlib`) and `dyna` (`.dyna`) dependencies.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tril::pkg_meta::{ContentHash, PackageMeta};
use tril::{DynaImage, TlibArchive};

use crate::cache::{DepCache, package_fingerprint, sanitize_cache_key, write_atomic_bytes};
use crate::lockfile::{LockedNeed, LockedPackage};
use crate::manifest::{LoadedPackage, TargetKind};
use crate::store::verify_dyna_bytes;

use super::{GraphBuildReport, build_package_graph_cached_with_cache};

pub struct BuildCacheCtx<'a> {
    pub deps_cache_dir: PathBuf,
    pub use_dep_cache: bool,
    pub std_tlib: Option<Arc<TlibArchive>>,
    pub std_fp: String,
    pub dep_cache: &'a mut DepCache,
}

fn verify_cached_tlib_bytes(bytes: &[u8], expected_name: &str) -> Option<TlibArchive> {
    let archive = TlibArchive::from_bytes(bytes).ok()?;
    if archive.meta.name != expected_name || archive.meta.content_hash.is_zero() {
        return None;
    }
    let expected = archive.compute_content_hash().ok()?;
    if expected != archive.meta.content_hash {
        return None;
    }
    Some(archive)
}

pub(super) fn dep_tlib_cache_path(deps_cache_dir: &Path, pkg_name: &str, fp: &str) -> PathBuf {
    let prefix = &fp[..fp.len().min(16)];
    deps_cache_dir.join(format!("{}-{prefix}.tlib", sanitize_cache_key(pkg_name)))
}

pub(super) fn dep_dyna_cache_path(deps_cache_dir: &Path, pkg_name: &str, fp: &str) -> PathBuf {
    let prefix = &fp[..fp.len().min(16)];
    deps_cache_dir.join(format!("{}-{prefix}.dyna", sanitize_cache_key(pkg_name)))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_or_build_dep_tlib(
    loaded: &LoadedPackage,
    lib_root: &Path,
    lib_entry: &Path,
    sub_dep_fps: &[(String, String)],
    emit_dyna_dir: Option<&Path>,
    cache_ctx: &mut BuildCacheCtx<'_>,
) -> Result<(Arc<TlibArchive>, String, GraphBuildReport), String> {
    let fp = package_fingerprint(
        &loaded.dir,
        &loaded.pkg_name,
        loaded.semver,
        &[],
        sub_dep_fps,
        &cache_ctx.std_fp,
        "tlib",
    )?;
    if let Some(cached) = cache_ctx.dep_cache.tlibs.get(&fp) {
        return Ok((Arc::clone(cached), fp, GraphBuildReport::default()));
    }
    let cache_path = dep_tlib_cache_path(&cache_ctx.deps_cache_dir, &loaded.pkg_name, &fp);
    if let Ok(bytes) = fs::read(&cache_path)
        && let Some(archive) = verify_cached_tlib_bytes(&bytes, &loaded.pkg_name)
    {
        let arc = Arc::new(archive);
        cache_ctx
            .dep_cache
            .tlibs
            .insert(fp.clone(), Arc::clone(&arc));
        return Ok((arc, fp, GraphBuildReport::default()));
    }

    let (sub_graph, sub_report) = build_package_graph_cached_with_cache(
        loaded,
        lib_root.to_path_buf(),
        false,
        false,
        emit_dyna_dir,
        None,
        Some(cache_ctx),
    )?;
    let meta = PackageMeta::new(&loaded.pkg_name, loaded.semver, ContentHash::ZERO);
    let bytes =
        tril::compile_file_to_tlib_bytes_with_meta_and_packages(lib_entry, meta, &sub_graph)
            .map_err(|e| e.render())?;
    let archive = TlibArchive::from_bytes(&bytes)
        .map_err(|e| format!("invalid compiled `.tlib` for '{}': {e}", loaded.pkg_name))?;
    let _ = write_atomic_bytes(&cache_path, &bytes);
    let arc = Arc::new(archive);
    cache_ctx
        .dep_cache
        .tlibs
        .insert(fp.clone(), Arc::clone(&arc));
    Ok((arc, fp, sub_report))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_or_build_dep_dyna(
    loaded: &LoadedPackage,
    lib_root: PathBuf,
    lib_entry: &Path,
    emit_dyna_dir: Option<&Path>,
    mut cache_ctx: Option<&mut BuildCacheCtx<'_>>,
) -> Result<(DynaImage, Vec<u8>, String, GraphBuildReport), String> {
    let (sub_graph, sub_report) = build_package_graph_cached_with_cache(
        loaded,
        lib_root,
        false,
        false,
        emit_dyna_dir,
        None,
        cache_ctx.as_deref_mut(),
    )?;
    let std_fp = cache_ctx.as_ref().map_or("", |c| c.std_fp.as_str());
    let fp = package_fingerprint(
        &loaded.dir,
        &loaded.pkg_name,
        loaded.semver,
        &[],
        &sub_report.dep_fingerprints,
        std_fp,
        "dyna",
    )?;
    if let Some(ctx) = cache_ctx.as_ref()
        && ctx.use_dep_cache
    {
        let cache_path = dep_dyna_cache_path(&ctx.deps_cache_dir, &loaded.pkg_name, &fp);
        if let Ok(bytes) = fs::read(&cache_path)
            && let Ok(image) = verify_dyna_bytes(&bytes)
        {
            return Ok((image, bytes, fp, sub_report));
        }
    }

    let meta = PackageMeta::new(&loaded.pkg_name, loaded.semver, ContentHash::ZERO);
    let bytes =
        tril::compile_file_to_dyna_bytes_with_meta_and_packages(lib_entry, meta, &sub_graph)
            .map_err(|e| e.render())?;
    let image = verify_dyna_bytes(&bytes)
        .map_err(|e| format!("invalid compiled `.dyna` for '{}': {e}", loaded.pkg_name))?;
    if let Some(ctx) = cache_ctx
        && ctx.use_dep_cache
    {
        let cache_path = dep_dyna_cache_path(&ctx.deps_cache_dir, &loaded.pkg_name, &fp);
        let _ = write_atomic_bytes(&cache_path, &bytes);
    }
    Ok((image, bytes, fp, sub_report))
}

pub(super) fn locked_tlib_from_archive(archive: &TlibArchive, source: String) -> LockedPackage {
    let needs = archive
        .dyna_needs
        .iter()
        .map(|n| LockedNeed {
            name: n.name.clone(),
            version_req: n.version_req.clone(),
            sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
        })
        .collect();
    LockedPackage {
        name: archive.meta.name.clone(),
        version: archive.meta.version.to_string(),
        kind: "tlib".into(),
        sha256: archive.meta.content_hash.to_hex(),
        store_key: None,
        source,
        needs,
    }
}

pub(super) fn should_cache_dep_as_tlib(loaded: &LoadedPackage) -> bool {
    loaded.kinds.contains(&TargetKind::Lib) && loaded.kinds != [TargetKind::Dyna]
}
