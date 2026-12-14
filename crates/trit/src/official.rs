//! Official BTVM runtime `.dyna` package auto-provisioning into `TRIT_STORE`.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tril::pkg_meta::VersionReq;

use crate::cache::BuildOptions;
use crate::manifest::load_project_context;
use crate::pipeline::{TargetSelector, build_context_with_build_options};
use crate::store::{StoredDyna, ingest_dyna};

pub const OFFICIAL_PACKAGES: &[&str] = &["btvm_ui"];

pub fn is_official_package(name: &str) -> bool {
    OFFICIAL_PACKAGES.contains(&name)
}

fn has_official_layout(dir: &Path) -> bool {
    dir.join("trit.toml").is_file() && dir.join("src").join("lib.tril").is_file()
}

pub fn find_official_source_dir(name: &str) -> Option<PathBuf> {
    if !is_official_package(name) {
        return None;
    }
    if let Some(raw) = env::var_os("BTVM_OFFICIAL_LIBS_DIR")
        && !raw.is_empty()
    {
        let cand = PathBuf::from(raw).join(name);
        if has_official_layout(&cand) {
            return Some(cand);
        }
    }
    if let Ok(cwd) = env::current_dir() {
        for anc in cwd.ancestors() {
            let cand = anc.join("libs").join(name);
            if has_official_layout(&cand) {
                return Some(cand);
            }
        }
    }
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors() {
            let cand = anc.join("libs").join(name);
            if has_official_layout(&cand) {
                return Some(cand);
            }
        }
    }
    if let Some(ws_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
    {
        let cand = ws_root.join("libs").join(name);
        if has_official_layout(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn provision_official_dyna(
    store_root: &Path,
    name: &str,
    req: &VersionReq,
) -> Result<Option<StoredDyna>, String> {
    let Some(src_dir) = find_official_source_dir(name) else {
        return Ok(None);
    };
    let manifest_path = src_dir.join("trit.toml");
    let ctx = load_project_context(&manifest_path)?;
    let pkg = ctx
        .packages
        .first()
        .ok_or_else(|| format!("official package '{name}' has no package entry"))?;
    if pkg.pkg_name != name || !req.matches(&pkg.semver) {
        return Ok(None);
    }

    let mut sink = io::sink();
    build_context_with_build_options(
        &ctx,
        &TargetSelector::Dyna,
        crate::pipeline::EmitMode::Tef,
        BuildOptions::default(),
        &mut sink,
    )
    .map_err(|e| format!("failed to build official package '{name}': {e}"))?;

    let dyna_path = ctx.target_dir.join("tril").join(format!("{name}.dyna"));
    let bytes = fs::read(&dyna_path).map_err(|e| {
        format!(
            "failed to read built official library '{}': {e}",
            dyna_path.display()
        )
    })?;
    let stored = ingest_dyna(store_root, &bytes)?;
    Ok(Some(stored))
}

pub fn sync_official_packages(
    store_root: &Path,
    out: &mut dyn Write,
) -> Result<Vec<StoredDyna>, String> {
    let any = VersionReq::parse("*")?;
    let mut synced = Vec::new();
    for &name in OFFICIAL_PACKAGES {
        match provision_official_dyna(store_root, name, &any)? {
            Some(stored) => {
                let _ = writeln!(
                    out,
                    "Synced official {} v{} ({}) -> {}",
                    stored.meta.name,
                    stored.meta.version,
                    stored.store_key,
                    stored.path.display()
                );
                synced.push(stored);
            }
            None => {
                return Err(format!(
                    "cannot locate official package source for '{name}' (set BTVM_OFFICIAL_LIBS_DIR)"
                ));
            }
        }
    }
    Ok(synced)
}
