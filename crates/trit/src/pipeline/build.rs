//! Build pipeline, closure collection, Store view sync, and `trit.lock` emission.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use tril::pkg_meta::{ContentHash, DynaNeed, PackageMeta, sha256};
use tril::tef::TefProgram;
use tril::{CompileKind, DynaImage, TlibArchive};

use crate::cache::{
    BuildOptions, CachedDynaRef, CachedOutput, DepCache, TargetCacheRecord, cached_needs_from,
    check_target_fresh, default_cache_dir, dyna_needs_from_cached, load_cached_stored_dynas,
    package_fingerprint, sanitize_cache_key, write_target_cache,
};
use crate::lockfile::{LockedNeed, LockedPackage, Lockfile, locked_dyna_from_meta, write_lockfile};
use crate::manifest::{
    BuildCacheCtx, GraphBuildReport, LoadedPackage, ProjectContext, TargetKind,
    build_package_graph_cached_with_cache, build_package_graph_for_entry,
    collect_declared_dyna_dirs, find_lib_entry,
};
use crate::store::{
    StoredDyna, collect_dyna_closure, default_store_dir, ingest_dyna, sync_project_view,
};

use super::{
    BuiltArtifact, EmitMode, TargetSelector, bin_entry, find_example_entry, render_compile_error,
};

pub(super) struct BuildClosure {
    pub use_lockfile: bool,
    pub seeds: Vec<StoredDyna>,
    pub extra_needs: Vec<DynaNeed>,
    pub locked: Vec<LockedPackage>,
    pub search_dirs: Vec<PathBuf>,
}

impl Default for BuildClosure {
    fn default() -> Self {
        Self::new(true)
    }
}

impl BuildClosure {
    pub(super) fn new(use_lockfile: bool) -> Self {
        Self {
            use_lockfile,
            seeds: Vec::new(),
            extra_needs: Vec::new(),
            locked: Vec::new(),
            search_dirs: Vec::new(),
        }
    }

    pub(super) fn absorb_report(&mut self, report: GraphBuildReport) {
        self.seeds.extend(report.stored_dynas);
        self.extra_needs.extend(report.root_dyna_needs);
        self.locked.extend(report.locked_packages);
    }

    pub(super) fn finalize(&self, ctx: &ProjectContext, out_base: &Path) -> Result<(), String> {
        let mut locked = self.locked.clone();
        if let Ok(store_root) = default_store_dir() {
            let mut dirs = self.search_dirs.clone();
            let view_dir = out_base.join("dyna");
            if out_base.is_dir() {
                dirs.push(out_base.to_path_buf());
            }
            let closure = collect_dyna_closure(&self.seeds, &self.extra_needs, &dirs, &store_root)?;
            let store_entries: Vec<StoredDyna> = closure
                .iter()
                .filter(|s| s.path.starts_with(&store_root))
                .cloned()
                .collect();
            for stored in &store_entries {
                let already = locked.iter().any(|p| {
                    p.store_key.as_deref() == Some(stored.store_key.as_str())
                        || (p.name == stored.meta.name
                            && p.sha256 == stored.meta.content_hash.to_hex())
                });
                if !already {
                    let needs = stored
                        .image
                        .dyna_needs
                        .iter()
                        .map(|n| LockedNeed {
                            name: n.name.clone(),
                            version_req: n.version_req.clone(),
                            sha256: (!n.preferred_hash.is_zero())
                                .then(|| n.preferred_hash.to_hex()),
                        })
                        .collect();
                    locked.push(locked_dyna_from_meta(&stored.meta, "store", needs));
                }
            }
            let view_entries: Vec<StoredDyna> = store_entries
                .into_iter()
                .filter(|s| !crate::official::is_official_package(&s.meta.name))
                .collect();
            if view_entries.is_empty() {
                if view_dir.is_dir() {
                    let _ = fs::remove_dir_all(&view_dir);
                }
            } else {
                sync_project_view(&view_dir, &view_entries)?;
            }
        }
        let lock = Lockfile {
            version: 1,
            packages: locked,
        };
        write_lockfile(&ctx.root_dir.join("trit.lock"), lock)
    }
}

pub fn build_context(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    emit: EmitMode,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    build_context_with_build_options(ctx, sel, emit, BuildOptions::default(), out)
}

/// Resolves dependencies ignoring pinned `trit.lock` hashes, rebuilds, updates views, and rewrites `trit.lock`.
pub fn update_context(ctx: &ProjectContext, out: &mut dyn Write) -> Result<(), String> {
    let opts = BuildOptions {
        use_cache: false,
        use_std_cache: true,
        use_lockfile: false,
    };
    build_context_with_build_options(ctx, &TargetSelector::Default, EmitMode::Tef, opts, out)?;
    let _ = writeln!(
        out,
        "   Updated lockfile {}",
        ctx.root_dir.join("trit.lock").display()
    );
    Ok(())
}

pub(super) fn make_cache_ctx<'a>(
    ctx: &ProjectContext,
    use_dep_cache: bool,
    use_std_cache: bool,
    dep_cache: &'a mut DepCache,
) -> Result<BuildCacheCtx<'a>, String> {
    let global_cache = default_cache_dir(&ctx.target_dir);
    let std_tlib = if use_std_cache {
        Some(tril::stdlib::load_or_build_std_tlib(Some(&global_cache)).map_err(|e| e.render())?)
    } else {
        None
    };
    let std_fp = if std_tlib.is_some() {
        tril::stdlib::std_source_fingerprint().to_hex()
    } else {
        "src".to_string()
    };
    Ok(BuildCacheCtx {
        deps_cache_dir: ctx.target_dir.join("tril").join("cache").join("deps"),
        use_dep_cache,
        std_tlib,
        std_fp,
        dep_cache,
    })
}

pub fn build_context_with_build_options(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    emit: EmitMode,
    opts: BuildOptions,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    let out_base = ctx.target_dir.join("tril");
    fs::create_dir_all(&out_base)
        .map_err(|e| format!("failed to create '{}': {e}", out_base.display()))?;

    let use_std_tlib = emit == EmitMode::Tef && opts.use_std_cache;
    let use_dep_cache = emit == EmitMode::Tef && opts.use_cache;
    let mut dep_cache = DepCache::default();
    let mut cache_ctx = make_cache_ctx(ctx, use_dep_cache, use_std_tlib, &mut dep_cache)?;

    let mut acc = BuildClosure::new(opts.use_lockfile);
    let mut last_artifact = None;
    for pkg in &ctx.packages {
        for d in collect_declared_dyna_dirs(pkg, false) {
            if !acc.search_dirs.contains(&d) {
                acc.search_dirs.push(d);
            }
        }
        match sel {
            TargetSelector::Lib => {
                let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) else {
                    return Err(format!(
                        "library target not found for '{}' (expected `src/lib.tril`)",
                        pkg.pkg_name
                    ));
                };
                build_lib_or_dyna_entry(
                    ctx,
                    pkg,
                    &lib_entry,
                    lib_root,
                    &out_base,
                    emit,
                    false,
                    opts.use_cache,
                    &mut cache_ctx,
                    &mut acc,
                    out,
                )?;
            }
            TargetSelector::Dyna => {
                let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) else {
                    return Err(format!(
                        "dynamic library target not found for '{}' (expected `src/lib.tril`)",
                        pkg.pkg_name
                    ));
                };
                build_lib_or_dyna_entry(
                    ctx,
                    pkg,
                    &lib_entry,
                    lib_root,
                    &out_base,
                    emit,
                    true,
                    opts.use_cache,
                    &mut cache_ctx,
                    &mut acc,
                    out,
                )?;
            }
            TargetSelector::Bin => {
                let main_path = bin_entry(pkg)?;
                let artifact = build_entry(
                    ctx,
                    pkg,
                    &main_path,
                    pkg.dir.join("src"),
                    &pkg.pkg_name,
                    &out_base,
                    emit,
                    false,
                    opts.use_cache,
                    &mut cache_ctx,
                    &mut acc,
                    out,
                )?;
                last_artifact = artifact;
            }
            TargetSelector::Example(name) => {
                let ex_path = find_example_entry(pkg, name)?;
                let ex_out = out_base.join("examples");
                fs::create_dir_all(&ex_out)
                    .map_err(|e| format!("failed to create '{}': {e}", ex_out.display()))?;
                let artifact = build_entry(
                    ctx,
                    pkg,
                    &ex_path,
                    pkg.dir.join("examples"),
                    name,
                    &ex_out,
                    emit,
                    true,
                    opts.use_cache,
                    &mut cache_ctx,
                    &mut acc,
                    out,
                )?;
                last_artifact = artifact;
            }
            TargetSelector::Default => {
                if pkg.kinds.contains(&TargetKind::Lib)
                    && let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir)
                {
                    if emit == EmitMode::Tef {
                        build_lib_or_dyna_entry(
                            ctx,
                            pkg,
                            &lib_entry,
                            lib_root,
                            &out_base,
                            emit,
                            false,
                            opts.use_cache,
                            &mut cache_ctx,
                            &mut acc,
                            out,
                        )?;
                    } else {
                        let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                        tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Lib)
                            .map_err(|e| render_compile_error(&lib_entry, &e))?;
                        let _ = writeln!(out, "   Checked {} (lib)", pkg.pkg_name);
                    }
                }
                if pkg.kinds.contains(&TargetKind::Dyna)
                    && let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir)
                {
                    if emit == EmitMode::Tef {
                        build_lib_or_dyna_entry(
                            ctx,
                            pkg,
                            &lib_entry,
                            lib_root,
                            &out_base,
                            emit,
                            true,
                            opts.use_cache,
                            &mut cache_ctx,
                            &mut acc,
                            out,
                        )?;
                    } else {
                        let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                        tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Dyna)
                            .map_err(|e| render_compile_error(&lib_entry, &e))?;
                        let _ = writeln!(out, "   Checked {} (dyna)", pkg.pkg_name);
                    }
                }
                if pkg.kinds.contains(&TargetKind::Bin) {
                    let main_path = pkg.dir.join("src").join("main.tril");
                    if main_path.is_file() {
                        let artifact = build_entry(
                            ctx,
                            pkg,
                            &main_path,
                            pkg.dir.join("src"),
                            &pkg.pkg_name,
                            &out_base,
                            emit,
                            false,
                            opts.use_cache,
                            &mut cache_ctx,
                            &mut acc,
                            out,
                        )?;
                        last_artifact = artifact;
                    }
                }
            }
        }
    }
    if emit == EmitMode::Tef {
        acc.finalize(ctx, &out_base)?;
    }
    Ok(last_artifact)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_lib_or_dyna_entry(
    ctx: &ProjectContext,
    pkg: &LoadedPackage,
    lib_entry: &Path,
    lib_root: PathBuf,
    out_dir: &Path,
    emit: EmitMode,
    is_dyna: bool,
    use_cache: bool,
    cache_ctx: &mut BuildCacheCtx<'_>,
    acc: &mut BuildClosure,
    out: &mut dyn Write,
) -> Result<(), String> {
    let ext = if is_dyna { "dyna" } else { "tlib" };
    let kind_label = if is_dyna { "dyna" } else { "lib" };
    if emit != EmitMode::Tef {
        return Err(format!(
            "target '{}' ({kind_label}) produces binary `.{ext}` archives and cannot use `--emit=mir` or `--emit=tasm`",
            pkg.pkg_name
        ));
    }
    let (graph, report) = build_package_graph_cached_with_cache(
        pkg,
        lib_root,
        false,
        false,
        Some(out_dir),
        acc.use_lockfile.then_some(ctx.root_dir.as_path()),
        Some(cache_ctx),
    )?;
    let input_fp = package_fingerprint(
        &pkg.dir,
        &pkg.pkg_name,
        pkg.semver,
        &[lib_entry],
        &report.dep_fingerprints,
        &cache_ctx.std_fp,
        &format!("build:{kind_label}"),
    )?;
    let cache_file = ctx
        .target_dir
        .join("tril")
        .join("cache")
        .join("targets")
        .join(format!(
            "{}.toml",
            sanitize_cache_key(&format!("{kind_label}__{}", pkg.pkg_name))
        ));
    let artifact_path = out_dir.join(format!("{}.{}", pkg.pkg_name, ext));
    if use_cache
        && let Some(rec) = check_target_fresh(&cache_file, &input_fp)
        && let Some(seeds) = load_cached_stored_dynas(&rec.stored_dynas)
    {
        acc.seeds.extend(seeds);
        acc.locked.extend(rec.locked);
        acc.extra_needs
            .extend(dyna_needs_from_cached(&rec.extra_needs));
        let _ = writeln!(
            out,
            "   Fresh {} ({kind_label}) -> {}",
            pkg.pkg_name,
            artifact_path.display()
        );
        return Ok(());
    }

    let mut target_stored_refs: Vec<CachedDynaRef> = report
        .stored_dynas
        .iter()
        .map(|s| CachedDynaRef {
            path: s.path.display().to_string(),
            store_key: s.store_key.clone(),
        })
        .collect();
    let mut target_locked = report.locked_packages.clone();
    let mut target_needs = report.root_dyna_needs.clone();
    acc.absorb_report(report);
    let meta = PackageMeta::new(&pkg.pkg_name, pkg.semver, ContentHash::ZERO);
    let bytes = if is_dyna {
        tril::compile_file_to_dyna_bytes_with_meta_and_packages(lib_entry, meta, &graph)
    } else {
        tril::compile_file_to_tlib_bytes_with_meta_and_packages(lib_entry, meta, &graph)
    }
    .map_err(|e| render_compile_error(lib_entry, &e))?;
    fs::write(&artifact_path, &bytes)
        .map_err(|e| format!("failed to write '{}': {e}", artifact_path.display()))?;
    if is_dyna {
        let img = DynaImage::from_bytes(&bytes)
            .map_err(|e| format!("invalid built .dyna '{}': {e}", artifact_path.display()))?;
        let needs = img
            .dyna_needs
            .iter()
            .map(|n| LockedNeed {
                name: n.name.clone(),
                version_req: n.version_req.clone(),
                sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
            })
            .collect();
        target_needs.extend(img.dyna_needs.iter().cloned());
        acc.extra_needs.extend(img.dyna_needs.iter().cloned());
        if let Ok(store_root) = default_store_dir() {
            let stored = ingest_dyna(&store_root, &bytes)?;
            target_stored_refs.push(CachedDynaRef {
                path: stored.path.display().to_string(),
                store_key: stored.store_key.clone(),
            });
            acc.seeds.push(stored.clone());
            let lp = LockedPackage {
                name: img.meta.name,
                version: img.meta.version.to_string(),
                kind: "dyna".into(),
                sha256: img.meta.content_hash.to_hex(),
                store_key: Some(stored.store_key),
                source: "root".into(),
                needs,
            };
            target_locked.push(lp.clone());
            acc.locked.push(lp);
        }
    } else if let Ok(archive) = TlibArchive::from_bytes(&bytes) {
        let needs = archive
            .dyna_needs
            .iter()
            .map(|n| LockedNeed {
                name: n.name.clone(),
                version_req: n.version_req.clone(),
                sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
            })
            .collect();
        target_needs.extend(archive.dyna_needs.iter().cloned());
        acc.extra_needs.extend(archive.dyna_needs);
        let lp = LockedPackage {
            name: archive.meta.name,
            version: archive.meta.version.to_string(),
            kind: "lib".into(),
            sha256: archive.meta.content_hash.to_hex(),
            store_key: None,
            source: "root".into(),
            needs,
        };
        target_locked.push(lp.clone());
        acc.locked.push(lp);
    }
    let _ = write_target_cache(
        &cache_file,
        &TargetCacheRecord {
            version: 1,
            input_fp,
            outputs: vec![CachedOutput {
                path: artifact_path.display().to_string(),
                sha256: sha256(&bytes).to_hex(),
            }],
            locked: target_locked,
            stored_dynas: target_stored_refs,
            extra_needs: cached_needs_from(&target_needs),
        },
    );
    let _ = writeln!(
        out,
        "   Finished {} ({kind_label}) -> {}",
        pkg.pkg_name,
        artifact_path.display()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_entry(
    ctx: &ProjectContext,
    pkg: &LoadedPackage,
    entry_path: &Path,
    entry_dir: PathBuf,
    artifact_stem: &str,
    out_dir: &Path,
    emit: EmitMode,
    is_example: bool,
    use_cache: bool,
    cache_ctx: &mut BuildCacheCtx<'_>,
    acc: &mut BuildClosure,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    let emit_view_base = ctx.target_dir.join("tril");
    let (graph, report) = build_package_graph_cached_with_cache(
        pkg,
        entry_dir,
        true,
        false,
        Some(&emit_view_base),
        acc.use_lockfile.then_some(ctx.root_dir.as_path()),
        Some(cache_ctx),
    )?;
    let kind_tag = if is_example {
        format!("example:{artifact_stem}")
    } else {
        "bin".to_string()
    };
    let input_fp = package_fingerprint(
        &pkg.dir,
        &pkg.pkg_name,
        pkg.semver,
        &[entry_path],
        &report.dep_fingerprints,
        &cache_ctx.std_fp,
        &kind_tag,
    )?;
    let cache_file = ctx
        .target_dir
        .join("tril")
        .join("cache")
        .join("targets")
        .join(format!(
            "{}.toml",
            sanitize_cache_key(&format!("{kind_tag}__{}", pkg.pkg_name))
        ));
    if emit == EmitMode::Tef && use_cache {
        let tef_path = out_dir.join(format!("{artifact_stem}.tef"));
        let map_path = out_dir.join(format!("{artifact_stem}.map"));
        if let Some(rec) = check_target_fresh(&cache_file, &input_fp)
            && let Some(seeds) = load_cached_stored_dynas(&rec.stored_dynas)
        {
            acc.seeds.extend(seeds);
            acc.locked.extend(rec.locked);
            acc.extra_needs
                .extend(dyna_needs_from_cached(&rec.extra_needs));
            let _ = writeln!(out, "   Fresh {} -> {}", pkg.pkg_name, tef_path.display());
            return Ok(Some(BuiltArtifact { tef_path, map_path }));
        }
    }

    let mut target_stored_refs: Vec<CachedDynaRef> = report
        .stored_dynas
        .iter()
        .map(|s| CachedDynaRef {
            path: s.path.display().to_string(),
            store_key: s.store_key.clone(),
        })
        .collect();
    let mut target_locked = report.locked_packages.clone();
    let mut target_needs = report.root_dyna_needs.clone();
    acc.absorb_report(report);
    match emit {
        EmitMode::Mir => {
            let mir = tril::compile_file_to_mir_with_packages(entry_path, &graph)
                .map_err(|e| render_compile_error(entry_path, &e))?;
            let path = out_dir.join(format!("{artifact_stem}.mir"));
            fs::write(&path, format!("{mir}"))
                .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;
            let _ = writeln!(out, "   Compiled {} -> {}", pkg.pkg_name, path.display());
            Ok(None)
        }
        EmitMode::Tasm => {
            let tasm = tril::compile_file_to_tasm_with_packages(entry_path, &graph)
                .map_err(|e| render_compile_error(entry_path, &e))?;
            let path = out_dir.join(format!("{artifact_stem}.tasm"));
            fs::write(&path, tasm)
                .map_err(|e| format!("failed to write '{}': {e}", path.display()))?;
            let _ = writeln!(out, "   Compiled {} -> {}", pkg.pkg_name, path.display());
            Ok(None)
        }
        EmitMode::Tef => {
            let meta = PackageMeta::new(&pkg.pkg_name, pkg.semver, ContentHash::ZERO);
            let (bytes, map) = tril::compile_file_to_tef_bytes_with_map_meta_perms_and_packages(
                entry_path,
                Some(meta),
                &pkg.permissions,
                &graph,
            )
            .map_err(|e| render_compile_error(entry_path, &e))?;
            if let Ok(prog) = TefProgram::from_bytes(&bytes) {
                let needs = prog
                    .dyna_needs
                    .iter()
                    .map(|n| LockedNeed {
                        name: n.name.clone(),
                        version_req: n.version_req.clone(),
                        sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
                    })
                    .collect();
                target_needs.extend(prog.dyna_needs.iter().cloned());
                acc.extra_needs.extend(prog.dyna_needs);
                let hash = prog
                    .meta
                    .as_ref()
                    .map(|m| m.content_hash)
                    .filter(|h| !h.is_zero())
                    .unwrap_or_else(|| sha256(&bytes));
                let lp = LockedPackage {
                    name: if is_example {
                        format!("example_{artifact_stem}")
                    } else {
                        pkg.pkg_name.clone()
                    },
                    version: pkg.semver.to_string(),
                    kind: "bin".into(),
                    sha256: hash.to_hex(),
                    store_key: None,
                    source: if is_example {
                        format!("example:{artifact_stem}")
                    } else {
                        "root".into()
                    },
                    needs,
                };
                target_locked.push(lp.clone());
                acc.locked.push(lp);
            }
            let tef_path = out_dir.join(format!("{artifact_stem}.tef"));
            let map_path = out_dir.join(format!("{artifact_stem}.map"));
            let tef_hash = sha256(&bytes).to_hex();
            let map_hash = sha256(map.as_bytes()).to_hex();
            fs::write(&tef_path, bytes)
                .map_err(|e| format!("failed to write '{}': {e}", tef_path.display()))?;
            fs::write(&map_path, map)
                .map_err(|e| format!("failed to write '{}': {e}", map_path.display()))?;
            let _ = write_target_cache(
                &cache_file,
                &TargetCacheRecord {
                    version: 1,
                    input_fp,
                    outputs: vec![
                        CachedOutput {
                            path: tef_path.display().to_string(),
                            sha256: tef_hash,
                        },
                        CachedOutput {
                            path: map_path.display().to_string(),
                            sha256: map_hash,
                        },
                    ],
                    locked: target_locked,
                    stored_dynas: std::mem::take(&mut target_stored_refs),
                    extra_needs: cached_needs_from(&target_needs),
                },
            );
            let _ = writeln!(
                out,
                "   Finished {} -> {}",
                pkg.pkg_name,
                tef_path.display()
            );
            Ok(Some(BuiltArtifact { tef_path, map_path }))
        }
    }
}
