//! Store management and `trit ldd` dynamic dependency inspection helpers.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use tril::DynaImage;
use tril::pkg_meta::{ContentHash, DynaNeed, PackageMeta, SemVer};
use tril::tef::TefProgram;

use crate::lockfile::read_lockfile;
use crate::manifest::{discover_manifest, load_project_context};
use crate::store::{
    default_store_dir, gc_store, ingest_dyna, list_store, resolve_need_across_paths,
    verify_dyna_bytes, verify_store,
};

pub fn cmd_store_path(out: &mut dyn Write) -> Result<i32, String> {
    let dir = default_store_dir()?;
    let _ = writeln!(out, "{}", dir.display());
    Ok(0)
}

pub fn cmd_store_list(out: &mut dyn Write) -> Result<i32, String> {
    let root = default_store_dir()?;
    let entries = list_store(&root)?;
    if entries.is_empty() {
        let _ = writeln!(out, "(empty store at {})", root.display());
        return Ok(0);
    }
    for entry in entries {
        let _ = writeln!(
            out,
            "{}\tv{}\t{}\t{}",
            entry.meta.name,
            entry.meta.version,
            entry.store_key,
            entry.path.display()
        );
    }
    Ok(0)
}

pub fn cmd_store_add(file: &Path, out: &mut dyn Write) -> Result<i32, String> {
    let bytes = fs::read(file).map_err(|e| format!("failed to read '{}': {e}", file.display()))?;
    let root = default_store_dir()?;
    let stored = ingest_dyna(&root, &bytes)?;
    let _ = writeln!(
        out,
        "Added {} v{} ({}) -> {}",
        stored.meta.name,
        stored.meta.version,
        stored.store_key,
        stored.path.display()
    );
    Ok(0)
}

pub fn cmd_store_verify(out: &mut dyn Write) -> Result<i32, String> {
    let root = default_store_dir()?;
    let entries = verify_store(&root)?;
    let _ = writeln!(
        out,
        "Verified {} store entry(s) in {}",
        entries.len(),
        root.display()
    );
    Ok(0)
}

pub fn cmd_store_sync_official(out: &mut dyn Write) -> Result<i32, String> {
    let root = default_store_dir()?;
    let _ = crate::official::sync_official_packages(&root, out)?;
    Ok(0)
}

pub fn cmd_store_gc(
    manifest_paths: &[PathBuf],
    lock_paths: &[PathBuf],
    out: &mut dyn Write,
) -> Result<i32, String> {
    let mut resolved_locks = Vec::new();
    for m in manifest_paths {
        let ctx = load_project_context(m)?;
        resolved_locks.push(ctx.root_dir.join("trit.lock"));
    }
    resolved_locks.extend(lock_paths.iter().cloned());
    if resolved_locks.is_empty() {
        let cwd = env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?;
        if let Ok(manifest) = discover_manifest(None, &cwd)
            && let Ok(ctx) = load_project_context(&manifest)
        {
            resolved_locks.push(ctx.root_dir.join("trit.lock"));
        }
    }
    if resolved_locks.is_empty() {
        return Err(
            "no lockfile found (run inside a project with `trit.lock` or pass `--lock <trit.lock>` / `--manifest-path <trit.toml>`)"
                .into(),
        );
    }

    let mut keep_keys = HashSet::new();
    for lock_path in resolved_locks {
        let Some(lock) = read_lockfile(&lock_path)? else {
            return Err(format!(
                "lockfile '{}' not found (run `trit build` or `trit update` first)",
                lock_path.display()
            ));
        };
        for pkg in &lock.packages {
            if let Some(key) = &pkg.store_key {
                keep_keys.insert(key.clone());
            } else if pkg.kind == "dyna"
                && let Ok(ver) = SemVer::parse(&pkg.version)
                && let Ok(hash) = ContentHash::from_hex(&pkg.sha256)
                && !hash.is_zero()
            {
                keep_keys.insert(PackageMeta::new(&pkg.name, ver, hash).store_key());
            }
        }
    }

    let root = default_store_dir()?;
    let (removed, kept) = gc_store(&root, &keep_keys)?;
    for key in &removed {
        let _ = writeln!(out, "Removed {key}");
    }
    let _ = writeln!(
        out,
        "GC complete: removed {} entry(s), kept {} entry(s)",
        removed.len(),
        kept
    );
    Ok(0)
}

pub fn cmd_ldd(
    binary: &Path,
    extra_stores: &[PathBuf],
    extra_dyna_dirs: &[PathBuf],
    out: &mut dyn Write,
) -> Result<i32, String> {
    let bytes =
        fs::read(binary).map_err(|e| format!("failed to read '{}': {e}", binary.display()))?;
    let (pkg_desc, root_needs) = if DynaImage::is_dyna_bytes(&bytes) {
        let img = match verify_dyna_bytes(&bytes) {
            Ok(img) => img,
            Err(_) => DynaImage::from_bytes(&bytes)
                .map_err(|e| format!("invalid .dyna '{}': {e}", binary.display()))?,
        };
        (
            format!(
                "{} v{} (sha256:{})",
                img.meta.name,
                img.meta.version,
                img.meta.content_hash.short_hex()
            ),
            img.dyna_needs,
        )
    } else {
        let prog = TefProgram::from_bytes(&bytes)
            .map_err(|e| format!("invalid TEF/DYNA binary '{}': {e}", binary.display()))?;
        let desc = if let Some(meta) = &prog.meta {
            format!(
                "{} v{} (sha256:{}) [TEF v{}]",
                meta.name,
                meta.version,
                meta.content_hash.short_hex(),
                prog.format_version()
            )
        } else {
            format!("<unversioned> [TEF v{}]", prog.format_version())
        };
        (desc, prog.dyna_needs)
    };

    let _ = writeln!(out, "Package: {pkg_desc}");
    if root_needs.is_empty() {
        let _ = writeln!(out, "Dynamic Needs: none (statically self-contained)");
        return Ok(0);
    }

    let mut search_dirs: Vec<PathBuf> = extra_stores
        .iter()
        .chain(extra_dyna_dirs.iter())
        .cloned()
        .collect();
    if let Some(parent) = binary.parent() {
        let local_view = parent.join("dyna");
        if local_view.is_dir() && !search_dirs.contains(&local_view) {
            search_dirs.push(local_view);
        }
        if parent.is_dir() && !search_dirs.contains(&parent.to_path_buf()) {
            search_dirs.push(parent.to_path_buf());
        }
    }
    let global_store = default_store_dir().ok();

    let _ = writeln!(out, "Dynamic Needs:");
    let mut visited = HashSet::new();
    let mut missing = false;
    for need in &root_needs {
        print_need_tree(
            need,
            &search_dirs,
            global_store.as_deref(),
            1,
            &mut visited,
            &mut missing,
            out,
        )?;
    }
    Ok(i32::from(missing))
}

fn print_need_tree(
    need: &DynaNeed,
    search_dirs: &[PathBuf],
    global_store: Option<&Path>,
    depth: usize,
    visited: &mut HashSet<String>,
    missing: &mut bool,
    out: &mut dyn Write,
) -> Result<(), String> {
    let indent = "  ".repeat(depth);
    let resolved = resolve_need_across_paths(need, search_dirs, global_store)?;
    match resolved {
        Some(stored) => {
            let repeated = !visited.insert(stored.store_key.clone());
            let suffix = if repeated { " [already listed]" } else { "" };
            let _ = writeln!(
                out,
                "{indent}{} ({}) => v{} [sha256:{}] ({}){suffix}",
                need.name,
                need.version_req,
                stored.meta.version,
                stored.meta.content_hash.short_hex(),
                stored.path.display()
            );
            if !repeated {
                for sub in &stored.image.dyna_needs {
                    print_need_tree(
                        sub,
                        search_dirs,
                        global_store,
                        depth + 1,
                        visited,
                        missing,
                        out,
                    )?;
                }
            }
        }
        None => {
            *missing = true;
            let _ = writeln!(
                out,
                "{indent}{} ({}) => NOT FOUND",
                need.name, need.version_req
            );
        }
    }
    Ok(())
}
