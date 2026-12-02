use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use tril::{diag::CompileError, CompileKind};

use crate::manifest::{
    build_package_graph_for_entry, find_lib_entry, validate_package_name, LoadedPackage,
    ProjectContext, TargetKind,
};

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
    Bin,
    Example(String),
}

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub schedule: Option<String>,
    pub profile: bool,
    pub trace: bool,
    pub trace_limit: Option<usize>,
    pub max_steps: Option<u64>,
    pub dirs: Vec<(PathBuf, bool)>,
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
    let raw_name = match explicit_name {
        Some(n) => n.to_string(),
        None => dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("cannot infer package name from '{}'", dir.display()))?
            .replace('-', "_"),
    };
    validate_package_name(&raw_name)?;

    if create_dir {
        if dir.exists() {
            return Err(format!("destination '{}' already exists", dir.display()));
        }
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create '{}': {e}", dir.display()))?;
    }
    let manifest_path = dir.join("trit.toml");
    if manifest_path.exists() {
        return Err(format!("'{}' already exists", manifest_path.display()));
    }

    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir)
        .map_err(|e| format!("failed to create '{}': {e}", src_dir.display()))?;

    let kind_str = if is_lib { "lib" } else { "bin" };
    let manifest = format!(
        "[package]\nname = \"{raw_name}\"\nversion = \"0.1.0\"\nkind = \"{kind_str}\"\n\n[dependencies]\n"
    );
    fs::write(&manifest_path, manifest)
        .map_err(|e| format!("failed to write '{}': {e}", manifest_path.display()))?;

    if is_lib {
        let lib_file = src_dir.join("lib.tril");
        if !lib_file.exists() {
            fs::write(
                &lib_file,
                "pub func sum2(a: i27, b: i27) -> i27 {\n    return a + b\n}\n",
            )
            .map_err(|e| format!("failed to write '{}': {e}", lib_file.display()))?;
        }
        let tests_dir = dir.join("tests");
        fs::create_dir_all(&tests_dir)
            .map_err(|e| format!("failed to create '{}': {e}", tests_dir.display()))?;
        let test_file = tests_dir.join("basic.tril");
        if !test_file.exists() {
            fs::write(
                &test_file,
                format!(
                    "use {raw_name}.sum2\n\nfunc main() -> i27 {{\n    if sum2(2, 3) != 5 {{ return 1 }}\n    return 0\n}}\n"
                ),
            )
            .map_err(|e| format!("failed to write '{}': {e}", test_file.display()))?;
        }
    } else {
        let main_file = src_dir.join("main.tril");
        if !main_file.exists() {
            fs::write(
                &main_file,
                "use std.io.println\n\nfunc main() -> i27 {\n    println(\"Hello from Tril!\")\n    return 0\n}\n",
            )
            .map_err(|e| format!("failed to write '{}': {e}", main_file.display()))?;
        }
    }
    Ok(())
}

fn render_compile_error(entry: &Path, err: &CompileError) -> String {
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

fn find_example_entry(pkg: &LoadedPackage, name: &str) -> Result<PathBuf, String> {
    let candidate = pkg.dir.join("examples").join(format!("{name}.tril"));
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(format!(
        "example '{name}' not found (expected '{}')",
        candidate.display()
    ))
}

fn bin_entry(pkg: &LoadedPackage) -> Result<PathBuf, String> {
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

pub fn build_context(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    emit: EmitMode,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    let out_base = ctx.target_dir.join("tril");
    fs::create_dir_all(&out_base)
        .map_err(|e| format!("failed to create '{}': {e}", out_base.display()))?;

    let mut last_artifact = None;
    for pkg in &ctx.packages {
        match sel {
            TargetSelector::Lib => {
                return Err(format!(
                    "cannot emit precompiled .tlib archive for '{}' yet: `.tlib` static linking is specified in docs/BTVM-Library-Specification.md §3 for Phase 2 (use `trit check --lib` for Phase 1 library verification)",
                    pkg.pkg_name
                ));
            }
            TargetSelector::Bin => {
                let main_path = bin_entry(pkg)?;
                let artifact = build_entry(
                    pkg,
                    &main_path,
                    pkg.dir.join("src"),
                    &pkg.pkg_name,
                    &out_base,
                    emit,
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
                    pkg,
                    &ex_path,
                    pkg.dir.join("examples"),
                    name,
                    &ex_out,
                    emit,
                    out,
                )?;
                last_artifact = artifact;
            }
            TargetSelector::Default => {
                if pkg.kinds.contains(&TargetKind::Lib) {
                    if let Some((lib_root, lib_entry)) = find_lib_entry(&pkg.dir) {
                        let graph = build_package_graph_for_entry(pkg, lib_root, false, false)?;
                        tril::check_file_with_packages(&lib_entry, &graph, CompileKind::Lib)
                            .map_err(|e| render_compile_error(&lib_entry, &e))?;
                        let _ = writeln!(out, "   Checked {} (lib)", pkg.pkg_name);
                    }
                }
                if pkg.kinds.contains(&TargetKind::Bin) {
                    let main_path = pkg.dir.join("src").join("main.tril");
                    if main_path.is_file() {
                        let artifact = build_entry(
                            pkg,
                            &main_path,
                            pkg.dir.join("src"),
                            &pkg.pkg_name,
                            &out_base,
                            emit,
                            out,
                        )?;
                        last_artifact = artifact;
                    }
                }
            }
        }
    }
    Ok(last_artifact)
}

fn build_entry(
    pkg: &LoadedPackage,
    entry_path: &Path,
    entry_dir: PathBuf,
    artifact_stem: &str,
    out_dir: &Path,
    emit: EmitMode,
    out: &mut dyn Write,
) -> Result<Option<BuiltArtifact>, String> {
    let graph = build_package_graph_for_entry(pkg, entry_dir, true, false)?;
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
            let (bytes, map) =
                tril::compile_file_to_tef_bytes_with_map_and_packages(entry_path, &graph)
                    .map_err(|e| render_compile_error(entry_path, &e))?;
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

pub fn locate_btvm_binary() -> PathBuf {
    if let Ok(explicit) = env::var("BTVM_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return path;
        }
    }
    let exe_name = format!("btvm{}", env::consts::EXE_SUFFIX);
    if let Ok(self_exe) = env::current_exe() {
        if let Some(parent) = self_exe.parent() {
            let sibling = parent.join(&exe_name);
            if sibling.is_file() {
                return sibling;
            }
            if parent.file_name().is_some_and(|n| n == "deps") {
                if let Some(grand) = parent.parent() {
                    let up = grand.join(&exe_name);
                    if up.is_file() {
                        return up;
                    }
                }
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
    if !opts.prog_args.is_empty() {
        args.push(OsString::from("--"));
        for a in &opts.prog_args {
            args.push(OsString::from(a));
        }
    }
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

    let btvm = locate_btvm_binary();
    let mut cmd_args = Vec::new();
    append_run_flags(&mut cmd_args, &artifact, opts);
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
    let tests_out = ctx.target_dir.join("tril").join("tests");
    fs::create_dir_all(&tests_out)
        .map_err(|e| format!("failed to create '{}': {e}", tests_out.display()))?;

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
            if let Some(f) = filter {
                if !test_name.contains(f) {
                    continue;
                }
            }

            let graph = build_package_graph_for_entry(pkg, tests_dir.clone(), true, true)?;
            let compiled =
                tril::compile_file_to_tef_bytes_with_map_and_packages(&test_path, &graph);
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
