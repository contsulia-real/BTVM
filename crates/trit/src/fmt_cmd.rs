//! `trit fmt` file discovery, `--check`, `--stdin`, and in-place formatting runner.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::cache::write_atomic_bytes;
use crate::manifest::{discover_manifest, load_project_context};

fn collect_tril_recursive(dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let rd = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", dir.display()))?;
    for entry in rd.filter_map(Result::ok) {
        let path = entry.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if path.is_dir() {
            if matches!(name, "target" | ".git" | "node_modules") {
                continue;
            }
            collect_tril_recursive(&path, out)?;
        } else if path.is_file() && path.extension().is_some_and(|e| e == "tril") {
            out.insert(path);
        }
    }
    Ok(())
}

fn gather_fmt_files(
    explicit: &[PathBuf],
    manifest_path: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    let mut files = BTreeSet::new();
    if explicit.is_empty() {
        let cwd = env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?;
        let manifest = discover_manifest(manifest_path, &cwd)?;
        let ctx = load_project_context(&manifest)?;
        for pkg in &ctx.packages {
            for sub in ["src", "examples", "tests"] {
                collect_tril_recursive(&pkg.dir.join(sub), &mut files)?;
            }
            let root_lib = pkg.dir.join("lib.tril");
            if root_lib.is_file() {
                files.insert(root_lib);
            }
        }
    } else {
        for p in explicit {
            if p.is_file() {
                files.insert(p.clone());
            } else if p.is_dir() {
                collect_tril_recursive(p, &mut files)?;
            } else {
                return Err(format!("path '{}' does not exist", p.display()));
            }
        }
    }
    Ok(files.into_iter().collect())
}

pub fn run_fmt_command(
    explicit_paths: &[PathBuf],
    manifest_path: Option<&Path>,
    check_only: bool,
    use_stdin: bool,
    out: &mut dyn Write,
) -> Result<i32, String> {
    if use_stdin {
        if !explicit_paths.is_empty() {
            return Err("cannot combine `--stdin` with file/directory arguments".into());
        }
        let mut src = String::new();
        io::stdin()
            .read_to_string(&mut src)
            .map_err(|e| format!("failed to read stdin: {e}"))?;
        let formatted = tril::fmt::format_source(&src).map_err(|e| e.render())?;
        if check_only {
            return Ok(i32::from(formatted != src));
        }
        out.write_all(formatted.as_bytes())
            .map_err(|e| format!("failed to write formatted output: {e}"))?;
        return Ok(0);
    }

    let files = gather_fmt_files(explicit_paths, manifest_path)?;
    let mut changed = 0usize;
    let total = files.len();

    for path in files {
        let src = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
        let formatted = tril::fmt::format_source(&src)
            .map_err(|e| e.render_with_fallback(&path.display().to_string(), Some(&src)))?;
        if formatted != src {
            changed += 1;
            if check_only {
                let _ = writeln!(out, "Diff in {}", path.display());
            } else {
                write_atomic_bytes(&path, formatted.as_bytes())?;
            }
        }
    }

    if check_only {
        Ok(i32::from(changed > 0))
    } else if changed > 0 {
        let _ = writeln!(out, "   Formatted {changed} of {total} file(s)");
        Ok(0)
    } else {
        let _ = writeln!(out, "   All {total} file(s) already formatted");
        Ok(0)
    }
}
