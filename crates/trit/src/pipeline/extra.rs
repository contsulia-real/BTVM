use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use crate::cache::{BuildOptions, default_cache_dir, write_atomic_bytes};
use crate::manifest::ProjectContext;

use super::{
    EmitMode, RunOptions, TargetSelector, build_context_with_build_options, locate_btvm_binary,
    merged_dyna_dirs, merged_stores,
};

pub fn clean_context(ctx: &ProjectContext, out: &mut dyn Write) -> Result<(), String> {
    let tril_out = ctx.target_dir.join("tril");
    if tril_out.exists() {
        fs::remove_dir_all(&tril_out)
            .map_err(|e| format!("failed to remove '{}': {e}", tril_out.display()))?;
        let _ = writeln!(out, "   Removed {}", tril_out.display());
    } else {
        let _ = writeln!(out, "   Nothing to clean ({})", tril_out.display());
    }
    Ok(())
}

pub fn precompile_std_command(out_path: Option<&Path>, out: &mut dyn Write) -> Result<(), String> {
    if let Some(dest) = out_path {
        let arc = tril::stdlib::build_std_tlib().map_err(|e| e.render())?;
        let bytes = arc
            .to_bytes()
            .map_err(|e| format!("std .tlib encode error: {e}"))?;
        write_atomic_bytes(dest, &bytes)?;
        let _ = writeln!(
            out,
            "   Precompiled std ({} bytes, sha256={}) -> {}",
            bytes.len(),
            arc.meta.content_hash.short_hex(),
            dest.display()
        );
        return Ok(());
    }
    let cache_dir = default_cache_dir(Path::new("target"));
    let arc = tril::stdlib::load_or_build_std_tlib(Some(&cache_dir)).map_err(|e| e.render())?;
    let cached = cache_dir.join(tril::stdlib::std_tlib_cache_filename());
    let _ = writeln!(
        out,
        "   Precompiled std (sha256={}) -> {}",
        arc.meta.content_hash.short_hex(),
        cached.display()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn debug_context(
    ctx: &ProjectContext,
    sel: &TargetSelector,
    opts: &RunOptions,
    build_opts: BuildOptions,
    debug_cmds: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<i32, String> {
    if ctx.packages.len() > 1 {
        return Err(
            "`trit debug` requires selecting a single package (`--manifest-path <pkg>/trit.toml`)"
                .into(),
        );
    }
    let effective_sel = match sel {
        TargetSelector::Default => TargetSelector::Bin,
        other => other.clone(),
    };
    let artifact =
        build_context_with_build_options(ctx, &effective_sel, EmitMode::Tef, build_opts, err)?
            .ok_or_else(|| "no debuggable binary target produced".to_string())?;

    let dyna_dirs = merged_dyna_dirs(ctx, &ctx.packages[0], false, &opts.dyna_dirs);
    let stores = merged_stores(ctx, &opts.stores);

    let btvm = locate_btvm_binary();
    let mut cmd_args = vec![
        OsString::from("debug"),
        artifact.tef_path.as_os_str().to_os_string(),
        OsString::from("--map"),
        artifact.map_path.as_os_str().to_os_string(),
    ];
    for c in debug_cmds {
        cmd_args.push(OsString::from("--cmd"));
        cmd_args.push(OsString::from(c));
    }
    if let Some(max_steps) = opts.max_steps {
        cmd_args.push(OsString::from("--max-steps"));
        cmd_args.push(OsString::from(max_steps.to_string()));
    }
    for (dir, ro) in &opts.dirs {
        cmd_args.push(OsString::from(if *ro { "--ro-dir" } else { "--dir" }));
        cmd_args.push(dir.as_os_str().to_os_string());
    }
    for dir in &dyna_dirs {
        cmd_args.push(OsString::from("--dyna-dir"));
        cmd_args.push(dir.as_os_str().to_os_string());
    }
    for store in &stores {
        cmd_args.push(OsString::from("--store"));
        cmd_args.push(store.as_os_str().to_os_string());
    }
    if !opts.prog_args.is_empty() {
        cmd_args.push(OsString::from("--"));
        for a in &opts.prog_args {
            cmd_args.push(OsString::from(a));
        }
    }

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
