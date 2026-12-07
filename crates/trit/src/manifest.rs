use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tril::perm::PermissionManifest;
use tril::pkg_meta::{SemVer, VersionReq};

mod graph;

pub use graph::{
    BuildCacheCtx, GraphBuildReport, build_package_graph_cached_with_cache,
    build_package_graph_for_entry, build_package_graph_for_entry_with_emit,
    build_package_graph_with_report,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetKind {
    Bin,
    Lib,
    Dyna,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum KindField {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Clone, Debug, Deserialize)]
pub struct PackageSection {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub kind: Option<KindField>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum DepValue {
    Version(String),
    Table(DepTable),
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct DepTable {
    pub path: Option<PathBuf>,
    pub tlib: Option<PathBuf>,
    pub dyna: Option<PathBuf>,
    pub version: Option<String>,
    pub package: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct WorkspaceSection {
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum PermListField {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PermissionsSection {
    #[serde(default)]
    pub net: Option<PermListField>,
    #[serde(default)]
    pub fs: Option<Vec<String>>,
    #[serde(default)]
    pub gui: Option<Vec<String>>,
}

impl PermissionsSection {
    pub fn to_manifest(&self) -> Result<PermissionManifest, String> {
        let mut rules = Vec::new();
        if let Some(net) = &self.net {
            match net {
                PermListField::Single(s) => rules.push(format!("net:{s}")),
                PermListField::Multiple(list) => {
                    for s in list {
                        rules.push(format!("net:{s}"));
                    }
                }
            }
        }
        if let Some(fs_rules) = &self.fs {
            for s in fs_rules {
                rules.push(format!("fs:{s}"));
            }
        }
        if let Some(gui_rules) = &self.gui {
            for s in gui_rules {
                rules.push(format!("gui:{s}"));
            }
        }
        PermissionManifest::new(rules)
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct ManifestFile {
    pub package: Option<PackageSection>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DepValue>,
    #[serde(rename = "dev-dependencies", default)]
    pub dev_dependencies: BTreeMap<String, DepValue>,
    pub workspace: Option<WorkspaceSection>,
    pub permissions: Option<PermissionsSection>,
}

#[derive(Clone, Debug)]
pub struct LoadedPackage {
    pub dir: PathBuf,
    pub manifest: ManifestFile,
    pub pkg_name: String,
    pub semver: SemVer,
    pub kinds: Vec<TargetKind>,
    pub permissions: PermissionManifest,
}

#[derive(Clone, Debug)]
pub struct ProjectContext {
    pub root_dir: PathBuf,
    pub target_dir: PathBuf,
    pub packages: Vec<LoadedPackage>,
}

pub fn validate_package_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("package name cannot be empty".into());
    };
    if !((first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric()))
    {
        return Err(format!(
            "invalid package name '{name}' (must be a valid Tril identifier)"
        ));
    }
    if name == "std" {
        return Err("package name 'std' is reserved for the Tril standard library".into());
    }
    Ok(())
}

pub fn discover_manifest(manifest_path: Option<&Path>, cwd: &Path) -> Result<PathBuf, String> {
    if let Some(path) = manifest_path {
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        if !resolved.is_file() {
            return Err(format!(
                "manifest file '{}' does not exist",
                resolved.display()
            ));
        }
        return Ok(resolved);
    }
    for dir in cwd.ancestors() {
        let candidate = dir.join("trit.toml");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "could not find `trit.toml` in '{}' or any parent directory",
        cwd.display()
    ))
}

pub fn parse_manifest(path: &Path) -> Result<ManifestFile, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("invalid '{}': {e}", path.display()))
}

fn parse_target_kinds(pkg: &PackageSection, dir: &Path) -> Result<Vec<TargetKind>, String> {
    let parse_one = |raw: &str| match raw {
        "bin" => Ok(TargetKind::Bin),
        "lib" => Ok(TargetKind::Lib),
        "dyna" => Ok(TargetKind::Dyna),
        other => Err(format!(
            "unknown target kind '{other}' in package '{}', expected 'bin', 'lib', or 'dyna'",
            pkg.name
        )),
    };
    let mut kinds = match &pkg.kind {
        Some(KindField::Single(s)) => vec![parse_one(s)?],
        Some(KindField::Multiple(list)) => {
            let mut out = Vec::new();
            for item in list {
                let k = parse_one(item)?;
                if !out.contains(&k) {
                    out.push(k);
                }
            }
            out
        }
        None => {
            let mut auto = Vec::new();
            if find_lib_entry(dir).is_some() {
                auto.push(TargetKind::Lib);
            }
            if dir.join("src").join("main.tril").is_file() {
                auto.push(TargetKind::Bin);
            }
            if auto.is_empty() {
                auto.push(TargetKind::Bin);
            }
            auto
        }
    };
    if kinds.is_empty() {
        return Err(format!("package '{}' declares empty `kind`", pkg.name));
    }
    kinds.sort_by_key(|k| match k {
        TargetKind::Lib => 0,
        TargetKind::Bin => 1,
        TargetKind::Dyna => 2,
    });
    Ok(kinds)
}

pub fn find_lib_entry(pkg_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let src_lib = pkg_dir.join("src").join("lib.tril");
    if src_lib.is_file() {
        return Some((pkg_dir.join("src"), src_lib));
    }
    let root_lib = pkg_dir.join("lib.tril");
    if root_lib.is_file() {
        return Some((pkg_dir.to_path_buf(), root_lib));
    }
    None
}

fn canonical_dir(dir: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(dir)
        .map_err(|e| format!("failed to resolve directory '{}': {e}", dir.display()))
}

fn load_single_package(manifest_path: &Path) -> Result<LoadedPackage, String> {
    let raw_dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = canonical_dir(raw_dir)?;
    let manifest = parse_manifest(manifest_path)?;
    let pkg = manifest
        .package
        .as_ref()
        .ok_or_else(|| format!("'{}' is missing `[package]`", manifest_path.display()))?;
    validate_package_name(&pkg.name)?;
    let semver = SemVer::parse(&pkg.version).map_err(|e| {
        format!(
            "invalid `[package].version` in '{}': {e}",
            manifest_path.display()
        )
    })?;
    let kinds = parse_target_kinds(pkg, &dir)?;
    let permissions = match &manifest.permissions {
        Some(sec) => sec.to_manifest().map_err(|e| {
            format!(
                "invalid `[permissions]` in '{}': {e}",
                manifest_path.display()
            )
        })?,
        None => PermissionManifest::default(),
    };
    let pkg_name = pkg.name.clone();
    Ok(LoadedPackage {
        dir,
        manifest,
        pkg_name,
        semver,
        kinds,
        permissions,
    })
}

fn find_enclosing_workspace(pkg_dir: &Path) -> Option<PathBuf> {
    let pkg_canon = fs::canonicalize(pkg_dir).ok()?;
    for ancestor in pkg_canon.ancestors().skip(1) {
        let ws_manifest_path = ancestor.join("trit.toml");
        if !ws_manifest_path.is_file() {
            continue;
        }
        let Ok(ws_manifest) = parse_manifest(&ws_manifest_path) else {
            continue;
        };
        let Some(ws) = ws_manifest.workspace else {
            continue;
        };
        for member in &ws.members {
            if let Ok(member_dir) = fs::canonicalize(ancestor.join(member))
                && member_dir == pkg_canon
            {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    None
}

pub fn load_project_context(manifest_path: &Path) -> Result<ProjectContext, String> {
    let manifest = parse_manifest(manifest_path)?;
    let raw_dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = canonical_dir(raw_dir)?;

    if manifest.package.is_none() {
        let ws = manifest.workspace.as_ref().ok_or_else(|| {
            format!(
                "'{}' must define `[package]` or `[workspace]`",
                manifest_path.display()
            )
        })?;
        if ws.members.is_empty() {
            return Err(format!(
                "'{}' defines empty `[workspace].members`",
                manifest_path.display()
            ));
        }
        let mut packages = Vec::with_capacity(ws.members.len());
        for member in &ws.members {
            let member_manifest = dir.join(member).join("trit.toml");
            packages.push(load_single_package(&member_manifest)?);
        }
        return Ok(ProjectContext {
            root_dir: dir.clone(),
            target_dir: dir.join("target"),
            packages,
        });
    }

    let pkg = load_single_package(manifest_path)?;
    let root_dir = find_enclosing_workspace(&pkg.dir).unwrap_or_else(|| pkg.dir.clone());
    let target_dir = root_dir.join("target");
    Ok(ProjectContext {
        root_dir,
        target_dir,
        packages: vec![pkg],
    })
}

fn validate_dep_alias(alias: &str, owner: &str) -> Result<(), String> {
    let mut chars = alias.chars();
    let Some(first) = chars.next() else {
        return Err(format!("empty dependency name in '{owner}'"));
    };
    if !((first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric()))
    {
        return Err(format!(
            "invalid dependency alias '{alias}' in '{owner}' (must be a valid Tril identifier)"
        ));
    }
    if alias == "std" {
        return Err(format!(
            "dependency alias 'std' in '{owner}' is reserved for the Tril standard library"
        ));
    }
    Ok(())
}

pub(super) enum DepTarget {
    Path {
        dir: PathBuf,
        version_req: Option<VersionReq>,
        pkg_override: Option<String>,
    },
    Tlib {
        file: PathBuf,
        version_req: Option<VersionReq>,
    },
    Dyna {
        file: PathBuf,
        version_req: Option<VersionReq>,
    },
    Store {
        pkg_name: String,
        req: VersionReq,
    },
}

fn resolve_dep_target(
    dep_name: &str,
    dep: &DepValue,
    owner_pkg: &LoadedPackage,
) -> Result<DepTarget, String> {
    let table = match dep {
        DepValue::Table(t) => t,
        DepValue::Version(ver) => {
            let req = VersionReq::parse(ver).map_err(|e| {
                format!(
                    "invalid version requirement for dependency '{dep_name}' in '{}': {e}",
                    owner_pkg.pkg_name
                )
            })?;
            return Ok(DepTarget::Store {
                pkg_name: dep_name.to_string(),
                req,
            });
        }
    };
    let version_req = table
        .version
        .as_deref()
        .map(|raw| {
            VersionReq::parse(raw).map_err(|e| {
                format!(
                    "invalid version requirement for dependency '{dep_name}' in '{}': {e}",
                    owner_pkg.pkg_name
                )
            })
        })
        .transpose()?;
    let spec_count = usize::from(table.path.is_some())
        + usize::from(table.tlib.is_some())
        + usize::from(table.dyna.is_some());
    if spec_count > 1 {
        return Err(format!(
            "dependency '{dep_name}' in '{}' cannot specify more than one of `path`, `tlib`, or `dyna`",
            owner_pkg.pkg_name
        ));
    }
    if let Some(rel_dyna) = &table.dyna {
        let candidate = owner_pkg.dir.join(rel_dyna);
        let canon = fs::canonicalize(&candidate).map_err(|e| {
            format!(
                "dyna dependency '{dep_name}' ('{}') in '{}': {e}",
                candidate.display(),
                owner_pkg.pkg_name
            )
        })?;
        return Ok(DepTarget::Dyna {
            file: canon,
            version_req,
        });
    }
    if let Some(rel_tlib) = &table.tlib {
        let candidate = owner_pkg.dir.join(rel_tlib);
        let canon = fs::canonicalize(&candidate).map_err(|e| {
            format!(
                "tlib dependency '{dep_name}' ('{}') in '{}': {e}",
                candidate.display(),
                owner_pkg.pkg_name
            )
        })?;
        return Ok(DepTarget::Tlib {
            file: canon,
            version_req,
        });
    }
    if let Some(rel_path) = &table.path {
        let candidate = owner_pkg.dir.join(rel_path);
        let canon = canonical_dir(&candidate)
            .map_err(|e| format!("dependency '{dep_name}' in '{}': {e}", owner_pkg.pkg_name))?;
        return Ok(DepTarget::Path {
            dir: canon,
            version_req,
            pkg_override: table.package.clone(),
        });
    }
    if let Some(req) = version_req {
        if let Some(k) = &table.kind
            && k != "dyna"
        {
            return Err(format!(
                "dependency '{dep_name}' in '{}' specifies unsupported store kind '{k}' (expected 'dyna')",
                owner_pkg.pkg_name
            ));
        }
        let pkg_name = table
            .package
            .clone()
            .unwrap_or_else(|| dep_name.to_string());
        validate_package_name(&pkg_name)?;
        return Ok(DepTarget::Store { pkg_name, req });
    }
    Err(format!(
        "dependency '{dep_name}' in '{}' is missing `version = \"...\"`, `path = \"...\"`, `tlib = \"...\"`, or `dyna = \"...\"`",
        owner_pkg.pkg_name
    ))
}

fn collect_dyna_dirs_recursive(
    pkg: &LoadedPackage,
    include_dev_deps: bool,
    visited_pkgs: &mut HashSet<PathBuf>,
    seen_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if !visited_pkgs.insert(pkg.dir.clone()) {
        return;
    }
    let tables = pkg.manifest.dependencies.values().chain(
        include_dev_deps
            .then_some(pkg.manifest.dev_dependencies.values())
            .into_iter()
            .flatten(),
    );
    for dep in tables {
        if let DepValue::Table(t) = dep {
            if let Some(rel_dyna) = &t.dyna
                && let Ok(canon) = fs::canonicalize(pkg.dir.join(rel_dyna))
                && let Some(parent) = canon.parent()
            {
                let dir = parent.to_path_buf();
                if seen_dirs.insert(dir.clone()) {
                    out.push(dir);
                }
            }
            if let Some(rel_path) = &t.path
                && let Ok(canon_dir) = canonical_dir(&pkg.dir.join(rel_path))
                && let Ok(dep_pkg) = load_single_package(&canon_dir.join("trit.toml"))
            {
                collect_dyna_dirs_recursive(&dep_pkg, false, visited_pkgs, seen_dirs, out);
            }
        }
    }
}

/// Collects parent directories of declared `{ dyna = "..." }` dependencies (recursively) for `--dyna-dir` mounting.
pub fn collect_declared_dyna_dirs(pkg: &LoadedPackage, include_dev_deps: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen_dirs = HashSet::new();
    let mut visited_pkgs = HashSet::new();
    collect_dyna_dirs_recursive(
        pkg,
        include_dev_deps,
        &mut visited_pkgs,
        &mut seen_dirs,
        &mut out,
    );
    out
}

#[cfg(test)]
mod tests;
