use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use tril::pkg_meta::{ContentHash, PackageMeta};
use tril::{CompileKind, diag::CompileError};

mod build;
pub mod inspect;

use crate::manifest::{
    LoadedPackage, ProjectContext, TargetKind, build_package_graph_for_entry,
    build_package_graph_with_report, collect_declared_dyna_dirs, find_lib_entry,
};
use build::{BuildClosure, build_lib_or_dyna_entry};
pub use build::{build_context, update_context};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmitMode {
    Tef,
    Mir,
    Tasm,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TargetSelector {
    Default,
    Lib,
    Dyna,
    Bin,
    Example(String),
}

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub schedule: Option<String>,
    pub backend: Option<String>,
    pub no_simd: bool,
    pub no_jit: bool,
    pub no_gpu: bool,
    pub profile: bool,
    pub trace: bool,
    pub trace_limit: Option<usize>,
    pub max_steps: Option<u64>,
    pub dirs: Vec<(PathBuf, bool)>,
    pub dyna_dirs: Vec<PathBuf>,
    pub stores: Vec<PathBuf>,
    pub prog_args: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BuiltArtifact {
    pub tef_path: PathBuf,
    pub map_path: PathBuf,
}

pub fn scaffold_project(
    dir: &Path,
    explicit_name: Option<&str>,
    is_lib: bool,
    create_dir: bool,
) -> Result<(), String> {
    crate::templates::create_from_template(
        if is_lib { "lib" } else { "bin" },
        dir,
        explicit_name,
        create_dir,
    )
}

pub(super) fn render_compile_error(entry: &Path, err: &CompileError) -> String {
    if err.file().is_some()
        && err.source().is_some()
        && err
            .related_errors()
            .iter()
            .all(|r| r.file().is_some() && r.source().is_some())
    {
        return err.render();
    }
    let src = fs::read_to_string(entry).ok();
    err.render_with_fallback(&entry.display().to_string(), src.as_deref())
}

pub(super) fn find_example_entry(pkg: &LoadedPackage, name: &str) -> Result<PathBuf, String> {
    let candidate = pkg.dir.join("examples").join(format!("{name}.tril"));
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(format!(
        "example '{name}' not found (expected '{}')",
        candidate.display()
    ))
}

pub(super) fn bin_entry(pkg: &LoadedPackage) -> Result<PathBuf, String> {
    let candidate = pkg.dir.join("src").join("main.tril");
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(format!(
        "binary entrypoint '{}' not found for package '{}'",
        candidate.display(),
        pkg.pkg_name
    ))
}

pub fn check_context(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), String> {
    for pkg in &ctx.packages {
        match sel {
            TargetSelector::Lib => {
                let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) else {
                    return Err(format!(
                        "library target not found for '{}' (expected `src/lib.tril`)",
                        pkg.pkg_name
                    ));
                };
                let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Lib)
                    .map_err(|e| render_compile_error(&lib_entry, &e))?;
                let _ = writeln!(out, "   Checking {} (lib)", pkg.pkg_name);
            }
            TargetSelector::Dyna => {
                let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) else {
                    return Err(format!(
                        "dynamic library target not found for '{}' (expected `src/lib.tril`)",
                        pkg.pkg_name
                    ));
                };
                let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Dyna)
                    .map_err(|e| render_compile_error(&lib_entry, &e))?;
                let _ = writeln!(out, "   Checking {} (dyna)", pkg.pkg_name);
            }
            TargetSelector::Bin => {
                let main_path = bin_entry(pkg)?;
                let graph = build_package_graph_for_entry(pkg, pkg.dir.join("src"), true, false)?;
                tril::check_file_with_packages(&main_path, &graph, CompileKind::Bin)
                    .map_err(|e| render_compile_error(&main_path, &e))?;
                let _ = writeln!(out, "   Checking {} (bin)", pkg.pkg_name);
            }
            TargetSelector::Example(name) => {
                let ex_path = find_example_entry(pkg, name)?;
                let graph =
                    build_package_graph_for_entry(pkg, pkg.dir.join("examples"), true, false)?;
                tril::check_file_with_packages(&ex_path, &graph, CompileKind::Bin)
                    .map_err(|e| render_compile_error(&ex_path, &e))?;
                let _ = writeln!(out, "   Checking {} (example '{name}')", pkg.pkg_name);
            }
            TargetSelector::Default => {
                let mut checked_any = false;
                if pkg.kinds.contains(&TargetKind::Lib) {
                    if let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) {
                        let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                        tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Lib)
                            .map_err(|e| render_compile_error(&lib_entry, &e))?;
                        let _ = writeln!(out, "   Checking {} (lib)", pkg.pkg_name);
                        checked_any = true;
                    } else if pkg.kinds == [TargetKind::Lib] {
                        return Err(format!(
                            "package '{}' declares `kind = \"lib\"` but `src/lib.tril` is missing",
                            pkg.pkg_name
                        ));
                    }
                }
                if pkg.kinds.contains(&TargetKind::Dyna) {
                    if let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) {
                        let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                        tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Dyna)
                            .map_err(|e| render_compile_error(&lib_entry, &e))?;
                        let _ = writeln!(out, "   Checking {} (dyna)", pkg.pkg_name);
                        checked_any = true;
                    } else if pkg.kinds == [TargetKind::Dyna] {
                        return Err(format!(
                            "package '{}' declares `kind = \"dyna\"` but `src/lib.tril` is missing",
                            pkg.pkg_name
                        ));
                    }
                }
                if pkg.kinds.contains(&TargetKind::Bin) {
                    let main_path = pkg.dir.join("src").join("main.tril");
                    if main_path.is_file() {
                        let graph =
                            build_package_graph_for_entry(pkg, pkg.dir.join("src"), true, false)?;
                        tril::check_file_with_packages(&main_path, &graph, CompileKind::Bin)
                            .map_err(|e| render_compile_error(&main_path, &e))?;
                        let _ = writeln!(out, "   Checking {} (bin)", pkg.pkg_name);
                        checked_any = true;
                    } else if pkg.kinds == [TargetKind::Bin] {
                        return Err(format!(
                            "package '{}' declares `kind = \"bin\"` but `src/main.tril` is missing",
                            pkg.pkg_name
                        ));
                    }
                }
                if !checked_any {
                    return Err(format!(
                        "no buildable `src/lib.tril` or `src/main.tril` found in '{}'",
                        pkg.pkg_name
                    ));
                }
            }
        }
    }
    let _ = err;
    Ok(())
}

pub fn locate_btvm_binary() -> PathBuf {
    if let Ok(explicit) = env::var("BTVM_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return path;
        }
    }
    let exe_name = format!("btvm{}", env::consts::EXE_SUFFIX);
    if let Ok(self_exe) = env::current_exe()
        && let Some(parent) = self_exe.parent()
    {
        let sibling = parent.join(&exe_name);
        if sibling.is_file() {
            return sibling;
        }
        if parent.file_name().is_some_and(|n| n == "deps")
            && let Some(grand) = parent.parent()
        {
            let up = grand.join(&exe_name);
            if up.is_file() {
                return up;
            }
        }
    }
    PathBuf::from(exe_name)
}

fn append_run_flags(args: &mut Vec<OsString>, artifact: &BuiltArtifact, opts: &RunOptions) {
    args.push(OsString::from("run"));
    args.push(artifact.tef_path.as_os_str().to_os_string());
    args.push(OsString::from("--symbols"));
    args.push(artifact.map_path.as_os_str().to_os_string());
    if let Some(ref sched) = opts.schedule {
        args.push(OsString::from("--schedule"));
        args.push(OsString::from(sched));
    }
    if let Some(ref backend) = opts.backend {
        args.push(OsString::from("--backend"));
        args.push(OsString::from(backend));
    }
    if opts.no_simd {
        args.push(OsString::from("--no-simd"));
    }
    if opts.no_jit {
        args.push(OsString::from("--no-jit"));
    }
    if opts.no_gpu {
        args.push(OsString::from("--no-gpu"));
    }
    if opts.profile {
        args.push(OsString::from("--profile"));
    }
    if opts.trace {
        args.push(OsString::from("--trace"));
    }
    if let Some(limit) = opts.trace_limit {
        args.push(OsString::from("--trace-limit"));
        args.push(OsString::from(limit.to_string()));
    }
    if let Some(max_steps) = opts.max_steps {
        args.push(OsString::from("--max-steps"));
        args.push(OsString::from(max_steps.to_string()));
    }
    for (dir, ro) in &opts.dirs {
        args.push(OsString::from(if *ro { "--ro-dir" } else { "--dir" }));
        args.push(dir.as_os_str().to_os_string());
    }
    for dir in &opts.dyna_dirs {
        args.push(OsString::from("--dyna-dir"));
        args.push(dir.as_os_str().to_os_string());
    }
    for store in &opts.stores {
        args.push(OsString::from("--store"));
        args.push(store.as_os_str().to_os_string());
    }
    if !opts.prog_args.is_empty() {
        args.push(OsString::from("--"));
        for a in &opts.prog_args {
            args.push(OsString::from(a));
        }
    }
}

fn merged_dyna_dirs(
    ctx: &ProjectContext,
    pkg: &LoadedPackage,
    include_dev: bool,
    explicit: &[PathBuf],
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };
    for p in explicit {
        push(p.clone());
    }
    for p in collect_declared_dyna_dirs(pkg, include_dev) {
        push(p);
    }
    let tril_out = ctx.target_dir.join("tril");
    let has_built_dyna = fs::read_dir(&tril_out).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|e| e.path().extension().is_some_and(|ext| ext == "dyna"))
    });
    if has_built_dyna {
        push(tril_out);
    }
    out
}

fn merged_stores(ctx: &ProjectContext, explicit: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };
    for p in explicit {
        push(p.clone());
    }
    let view_dir = ctx.target_dir.join("tril").join("dyna");
    if view_dir.is_dir() {
        push(view_dir);
    }
    out
}

pub fn run_context(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    opts: &RunOptions,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<i32, String> {
    if ctx.packages.len() > 1 {
        return Err(
            "`trit run` requires selecting a single package (`--manifest-path <pkg>/trit.toml`)"
                .into(),
        );
    }
    let effective_sel = match sel {
        TargetSelector::Default => TargetSelector::Bin,
        other => other.clone(),
    };
    let artifact = build_context(ctx, &effective_sel, EmitMode::Tef, err)?
        .ok_or_else(|| "no runnable binary target produced".to_string())?;

    let mut run_opts = opts.clone();
    run_opts.dyna_dirs = merged_dyna_dirs(ctx, &ctx.packages[0], false, &opts.dyna_dirs);
    run_opts.stores = merged_stores(ctx, &opts.stores);

    let btvm = locate_btvm_binary();
    let mut cmd_args = Vec::new();
    append_run_flags(&mut cmd_args, &artifact, &run_opts);
    if live_stdio {
        let status = Command::new(&btvm)
            .args(&cmd_args)
            .status()
            .map_err(|e| format!("failed to launch '{}': {e}", btvm.display()))?;
        Ok(status.code().unwrap_or(1))
    } else {
        let output = Command::new(&btvm)
            .args(&cmd_args)
            .output()
            .map_err(|e| format!("failed to launch '{}': {e}", btvm.display()))?;
        let _ = out.write_all(&output.stdout);
        let _ = err.write_all(&output.stderr);
        Ok(output.status.code().unwrap_or(1))
    }
}

pub fn test_context(
    ctx: &ProjectContext,
    filter: Option<&str>,
    opts: &RunOptions,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let tril_out = ctx.target_dir.join("tril");
    let tests_out = tril_out.join("tests");
    fs::create_dir_all(&tests_out)
        .map_err(|e| format!("failed to create '{}': {e}", tests_out.display()))?;
    let mut test_acc = BuildClosure::default();
    for pkg in &ctx.packages {
        for d in collect_declared_dyna_dirs(pkg, true) {
            if !test_acc.search_dirs.contains(&d) {
                test_acc.search_dirs.push(d);
            }
        }
        if pkg.kinds.contains(&TargetKind::Dyna)
            && let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir)
        {
            build_lib_or_dyna_entry(
                ctx,
                pkg,
                &lib_entry,
                lib_root,
                &tril_out,
                EmitMode::Tef,
                true,
                &mut test_acc,
                out,
            )?;
        }
    }

    let btvm = locate_btvm_binary();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut failures: Vec<(String, String)> = Vec::new();

    for pkg in &ctx.packages {
        let tests_dir = pkg.dir.join("tests");
        if !tests_dir.is_dir() {
            continue;
        }
        let mut entries: Vec<PathBuf> = fs::read_dir(&tests_dir)
            .map_err(|e| format!("failed to read '{}': {e}", tests_dir.display()))?
            .filter_map(|res| res.ok().map(|entry| entry.path()))
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "tril"))
            .collect();
        entries.sort();

        for test_path in entries {
            let stem = test_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("test");
            let test_name = format!("{}::{stem}", pkg.pkg_name);
            if let Some(f) = filter
                && !test_name.contains(f)
            {
                continue;
            }

            let (graph, report) = build_package_graph_with_report(
                pkg,
                tests_dir.clone(),
                true,
                true,
                Some(&tril_out),
                Some(&ctx.root_dir),
            )?;
            test_acc.absorb_report(report);
            test_acc.finalize(ctx, &tril_out)?;
            let meta = PackageMeta::new(&pkg.pkg_name, pkg.semver, ContentHash::ZERO);
            let compiled = tril::compile_file_to_tef_bytes_with_map_meta_and_packages(
                &test_path,
                Some(meta),
                &graph,
            );
            let (bytes, map) = match compiled {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = writeln!(out, "test {test_name} ... FAILED (compile)");
                    failed += 1;
                    failures.push((test_name, render_compile_error(&test_path, &e)));
                    continue;
                }
            };

            let artifact_stem = format!("{}__{stem}", pkg.pkg_name);
            let tef_path = tests_out.join(format!("{artifact_stem}.tef"));
            let map_path = tests_out.join(format!("{artifact_stem}.map"));
            fs::write(&tef_path, bytes)
                .map_err(|e| format!("failed to write '{}': {e}", tef_path.display()))?;
            fs::write(&map_path, map)
                .map_err(|e| format!("failed to write '{}': {e}", map_path.display()))?;

            let mut run_opts = opts.clone();
            run_opts.dyna_dirs = merged_dyna_dirs(ctx, pkg, true, &opts.dyna_dirs);
            run_opts.stores = merged_stores(ctx, &opts.stores);
            if run_opts.max_steps.is_none() {
                run_opts.max_steps = Some(50_000_000);
            }
            let artifact = BuiltArtifact { tef_path, map_path };
            let mut cmd_args = Vec::new();
            append_run_flags(&mut cmd_args, &artifact, &run_opts);
            let output = Command::new(&btvm)
                .args(&cmd_args)
                .output()
                .map_err(|e| format!("failed to launch '{}': {e}", btvm.display()))?;

            if output.status.success() {
                let _ = writeln!(out, "test {test_name} ... ok");
                passed += 1;
            } else {
                let _ = writeln!(out, "test {test_name} ... FAILED");
                failed += 1;
                let mut detail = String::new();
                if !output.stdout.is_empty() {
                    detail.push_str(&format!(
                        "--- stdout ---\n{}",
                        String::from_utf8_lossy(&output.stdout)
                    ));
                }
                if !output.stderr.is_empty() {
                    detail.push_str(&format!(
                        "--- stderr ---\n{}",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
                failures.push((test_name, detail));
            }
        }
    }

    if !failures.is_empty() {
        let _ = writeln!(err, "\nfailures:\n");
        for (name, detail) in &failures {
            let _ = writeln!(err, "---- {name} ----\n{detail}");
        }
    }
    let summary = if failed == 0 { "ok" } else { "FAILED" };
    let _ = writeln!(
        out,
        "\ntest result: {summary}. {passed} passed; {failed} failed"
    );
    Ok(i32::from(failed > 0))
}
