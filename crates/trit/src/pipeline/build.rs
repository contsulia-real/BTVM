//! Build pipeline, closure collection, Store view sync, and `trit.lock` emission.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use tril::pkg_meta::{ContentHash, DynaNeed, PackageMeta, sha256};
use tril::tef::TefProgram;
use tril::{CompileKind, DynaImage, TlibArchive};

use crate::lockfile::{LockedNeed, LockedPackage, Lockfile, locked_dyna_from_meta, write_lockfile};
use crate::manifest::{
    GraphBuildReport, LoadedPackage, ProjectContext, TargetKind, build_package_graph_for_entry,
    build_package_graph_with_report, collect_declared_dyna_dirs, find_lib_entry,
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
            let view_entries: Vec<StoredDyna> = closure
                .iter()
                .filter(|s| s.path.starts_with(&store_root))
                .cloned()
                .collect();
            for stored in &view_entries {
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
            sync_project_view(&view_dir, &view_entries)?;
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
    build_context_with_options(ctx, sel, emit, true, out)
}

/// Resolves dependencies ignoring pinned `trit.lock` hashes, rebuilds, updates views, and rewrites `trit.lock`.
pub fn update_context(ctx: &ProjectContext, out: &mut dyn Write) -> Result<(), String> {
    build_context_with_options(ctx, &TargetSelector::Default, EmitMode::Tef, false, out)?;
    let _ = writeln!(
        out,
        "   Updated lockfile {}",
        ctx.root_dir.join("trit.lock").display()
    );
    Ok(())
}

pub fn build_context_with_options(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    emit: EmitMode,
    use_lockfile: bool,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    let out_base = ctx.target_dir.join("tril");
    fs::create_dir_all(&out_base)
        .map_err(|e| format!("failed to create '{}': {e}", out_base.display()))?;

    let mut acc = BuildClosure::new(use_lockfile);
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
                    ctx, pkg, &lib_entry, lib_root, &out_base, emit, false, &mut acc, out,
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
                    ctx, pkg, &lib_entry, lib_root, &out_base, emit, true, &mut acc, out,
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
                            ctx, pkg, &lib_entry, lib_root, &out_base, emit, false, &mut acc, out,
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
                            ctx, pkg, &lib_entry, lib_root, &out_base, emit, true, &mut acc, out,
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
    let (graph, report) = build_package_graph_with_report(
        pkg,
        lib_root,
        false,
        false,
        Some(out_dir),
        acc.use_lockfile.then_some(ctx.root_dir.as_path()),
    )?;
    acc.absorb_report(report);
    let meta = PackageMeta::new(&pkg.pkg_name, pkg.semver, ContentHash::ZERO);
    let bytes = if is_dyna {
        tril::compile_file_to_dyna_bytes_with_meta_and_packages(lib_entry, meta, &graph)
    } else {
        tril::compile_file_to_tlib_bytes_with_meta_and_packages(lib_entry, meta, &graph)
    }
    .map_err(|e| render_compile_error(lib_entry, &e))?;
    let artifact_path = out_dir.join(format!("{}.{}", pkg.pkg_name, ext));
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
        acc.extra_needs.extend(img.dyna_needs.iter().cloned());
        if let Ok(store_root) = default_store_dir() {
            let stored = ingest_dyna(&store_root, &bytes)?;
            acc.seeds.push(stored.clone());
            acc.locked.push(LockedPackage {
                name: img.meta.name,
                version: img.meta.version.to_string(),
                kind: "dyna".into(),
                sha256: img.meta.content_hash.to_hex(),
                store_key: Some(stored.store_key),
                source: "root".into(),
                needs,
            });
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
        acc.extra_needs.extend(archive.dyna_needs);
        acc.locked.push(LockedPackage {
            name: archive.meta.name,
            version: archive.meta.version.to_string(),
            kind: "lib".into(),
            sha256: archive.meta.content_hash.to_hex(),
            store_key: None,
            source: "root".into(),
            needs,
        });
    }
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
    acc: &mut BuildClosure,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    let emit_view_base = ctx.target_dir.join("tril");
    let (graph, report) = build_package_graph_with_report(
        pkg,
        entry_dir,
        true,
        false,
        Some(&emit_view_base),
        acc.use_lockfile.then_some(ctx.root_dir.as_path()),
    )?;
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
            let (bytes, map) = tril::compile_file_to_tef_bytes_with_map_meta_and_packages(
                entry_path,
                Some(meta),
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
                acc.extra_needs.extend(prog.dyna_needs);
                let hash = prog
                    .meta
                    .as_ref()
                    .map(|m| m.content_hash)
                    .filter(|h| !h.is_zero())
                    .unwrap_or_else(|| sha256(&bytes));
                acc.locked.push(LockedPackage {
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
                });
            }
            let tef_path = out_dir.join(format!("{artifact_stem}.tef"));
            let map_path = out_dir.join(format!("{artifact_stem}.map"));
            fs::write(&tef_path, bytes)
                .map_err(|e| format!("failed to write '{}': {e}", tef_path.display()))?;
            fs::write(&map_path, map)
                .map_err(|e| format!("failed to write '{}': {e}", map_path.display()))?;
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
