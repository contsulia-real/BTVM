//! Precompiled Tril standard library (`std.tlib`) builder and fingerprint cache.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use btvm::pkg_meta::{ContentHash, PackageMeta, SemVer, sha256};
use tasm::tlib::TlibArchive;

use crate::diag::CompileError;
use crate::module::{STD_MODULES, builtin_std_source, load_std_bundle_graph};
use crate::span::Span;
use crate::tlib_emit::compile_graph_to_tlib_with_meta;

static IN_MEMORY_STD_TLIB: OnceLock<Arc<TlibArchive>> = OnceLock::new();

/// Computes a deterministic SHA-256 fingerprint over all built-in `std.*` module sources.
pub fn std_source_fingerprint() -> ContentHash {
    let mut data = Vec::from(&b"btvm-std-tlib-v1\0"[..]);
    for name in STD_MODULES {
        let key = vec!["std".to_string(), (*name).to_string()];
        let src = builtin_std_source(&key).unwrap_or("");
        data.extend_from_slice(name.as_bytes());
        data.push(0);
        data.extend_from_slice(&(src.len() as u64).to_le_bytes());
        data.extend_from_slice(src.as_bytes());
    }
    sha256(&data)
}

/// Returns the deterministic cache filename for the precompiled standard library (`std-<fp16>.tlib`).
pub fn std_tlib_cache_filename() -> String {
    let fp = std_source_fingerprint().to_hex();
    format!("std-{}.tlib", &fp[..16])
}

/// Compiles all 17 built-in `std.*` modules into a single precompiled `TlibArchive`.
pub fn build_std_tlib() -> Result<TlibArchive, CompileError> {
    let graph = load_std_bundle_graph()?;
    let meta = PackageMeta::new("std", SemVer::ZERO_ONE_ZERO, ContentHash::ZERO);
    compile_graph_to_tlib_with_meta(&graph, meta)
}

fn verify_cached_std_bytes(bytes: &[u8]) -> Option<TlibArchive> {
    let archive = TlibArchive::from_bytes(bytes).ok()?;
    if archive.meta.name != "std" || archive.meta.content_hash.is_zero() {
        return None;
    }
    let expected = archive.compute_content_hash().ok()?;
    if expected != archive.meta.content_hash {
        return None;
    }
    Some(archive)
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    if let Err(rename_err) = fs::rename(&tmp, path) {
        if let Err(copy_err) = fs::copy(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "failed to finalize '{}' (rename: {rename_err}; copy: {copy_err})",
                path.display()
            ));
        }
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

/// Loads `std.tlib` from an optional cache directory (or process-wide memory cache), building and
/// atomically caching it on a miss.
pub fn load_or_build_std_tlib(cache_dir: Option<&Path>) -> Result<Arc<TlibArchive>, CompileError> {
    let cache_path: Option<PathBuf> = cache_dir.map(|d| d.join(std_tlib_cache_filename()));

    if let Some(arc) = IN_MEMORY_STD_TLIB.get() {
        if let Some(path) = &cache_path
            && !path.is_file()
            && let Ok(bytes) = arc.to_bytes()
        {
            let _ = write_atomic_bytes(path, &bytes);
        }
        return Ok(Arc::clone(arc));
    }

    if let Some(path) = &cache_path
        && let Ok(bytes) = fs::read(path)
        && let Some(archive) = verify_cached_std_bytes(&bytes)
    {
        let arc = Arc::new(archive);
        let _ = IN_MEMORY_STD_TLIB.set(Arc::clone(&arc));
        return Ok(Arc::clone(IN_MEMORY_STD_TLIB.get().unwrap_or(&arc)));
    }

    let archive = build_std_tlib()?;
    if let Some(path) = &cache_path {
        let bytes = archive.to_bytes().map_err(|e| {
            CompileError::new(Span::default(), format!("std .tlib encode error: {e}"))
        })?;
        let _ = write_atomic_bytes(path, &bytes);
    }
    let arc = Arc::new(archive);
    let _ = IN_MEMORY_STD_TLIB.set(Arc::clone(&arc));
    Ok(Arc::clone(IN_MEMORY_STD_TLIB.get().unwrap_or(&arc)))
}
