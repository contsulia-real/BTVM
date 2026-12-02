use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tril::module::FsModuleSource;
use tril::{PackageGraph, PackageId, PackageSpec};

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
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct WorkspaceSection {
    #[serde(default)]
    pub members: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct ManifestFile {
    pub package: Option<PackageSection>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DepValue>,
    #[serde(rename = "dev-dependencies", default)]
    pub dev_dependencies: BTreeMap<String, DepValue>,
    pub workspace: Option<WorkspaceSection>,
}

#[derive(Clone, Debug)]
pub struct LoadedPackage {
    pub dir: PathBuf,
    pub manifest: ManifestFile,
    pub pkg_name: String,
    pub kinds: Vec<TargetKind>,
}

#[derive(Clone, Debug)]
pub struct ProjectContext {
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
    let kinds = parse_target_kinds(pkg, &dir)?;
    let pkg_name = pkg.name.clone();
    Ok(LoadedPackage {
        dir,
        manifest,
        pkg_name,
        kinds,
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
            if let Ok(member_dir) = fs::canonicalize(ancestor.join(member)) {
                if member_dir == pkg_canon {
                    return Some(ancestor.to_path_buf());
                }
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
            target_dir: dir.join("target"),
            packages,
        });
    }

    let pkg = load_single_package(manifest_path)?;
    let target_dir = find_enclosing_workspace(&pkg.dir)
        .unwrap_or_else(|| pkg.dir.clone())
        .join("target");
    Ok(ProjectContext {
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

fn resolve_dep_dir(
    dep_name: &str,
    dep: &DepValue,
    owner_pkg: &LoadedPackage,
) -> Result<PathBuf, String> {
    let table = match dep {
        DepValue::Table(t) => t,
        DepValue::Version(ver) => {
            return Err(format!(
                "dependency '{dep_name} = \"{ver}\"' in '{}' requires registry support (Phase 2); specify `path = \"...\"` in Phase 1",
                owner_pkg.pkg_name
            ));
        }
    };
    if let Some(tlib) = &table.tlib {
        return Err(format!(
            "precompiled static dependency '{dep_name}' (`tlib = \"{}\"` ) is specified in docs/BTVM-Library-Specification.md §3 for Phase 2",
            tlib.display()
        ));
    }
    if let Some(dyna) = &table.dyna {
        return Err(format!(
            "runtime shared library dependency '{dep_name}' (`dyna = \"{}\"` ) is specified in docs/BTVM-Library-Specification.md §4 for Phase 2",
            dyna.display()
        ));
    }
    let Some(rel_path) = &table.path else {
        return Err(format!(
            "dependency '{dep_name}' in '{}' is missing `path = \"...\"`",
            owner_pkg.pkg_name
        ));
    };
    let candidate = owner_pkg.dir.join(rel_path);
    canonical_dir(&candidate)
        .map_err(|e| format!("dependency '{dep_name}' in '{}': {e}", owner_pkg.pkg_name))
}

struct GraphBuilder {
    packages: Vec<PackageSpec>,
    canon_to_id: HashMap<PathBuf, PackageId>,
    visiting: HashSet<PathBuf>,
}

impl GraphBuilder {
    fn resolve_dep_package(&mut self, pkg_dir: &Path) -> Result<PackageId, String> {
        let canon = canonical_dir(pkg_dir)?;
        if self.visiting.contains(&canon) {
            return Err(format!(
                "circular package dependency involving '{}'",
                canon.display()
            ));
        }
        if let Some(&id) = self.canon_to_id.get(&canon) {
            return Ok(id);
        }
        self.visiting.insert(canon.clone());
        let manifest_path = canon.join("trit.toml");
        if !manifest_path.is_file() {
            return Err(format!(
                "dependency at '{}' is missing `trit.toml`",
                canon.display()
            ));
        }
        let loaded = load_single_package(&manifest_path)?;
        let Some((lib_root, _)) = find_lib_entry(&canon) else {
            return Err(format!(
                "dependency package '{}' at '{}' is missing `src/lib.tril` (or `lib.tril`)",
                loaded.pkg_name,
                canon.display()
            ));
        };

        let id = PackageId(self.packages.len());
        self.canon_to_id.insert(canon.clone(), id);
        self.packages.push(PackageSpec {
            id,
            name: loaded.pkg_name.clone(),
            source: Box::new(FsModuleSource { root_dir: lib_root }),
            deps: HashMap::new(),
        });

        let mut dep_map = HashMap::new();
        for (alias, dep_val) in &loaded.manifest.dependencies {
            validate_dep_alias(alias, &loaded.pkg_name)?;
            let dep_dir = resolve_dep_dir(alias, dep_val, &loaded)?;
            let dep_id = self.resolve_dep_package(&dep_dir)?;
            dep_map.insert(alias.clone(), dep_id);
        }
        self.packages[id.0].deps = dep_map;
        self.visiting.remove(&canon);
        Ok(id)
    }
}

pub fn build_package_graph_for_entry(
    pkg: &LoadedPackage,
    entry_dir: PathBuf,
    mount_self_lib: bool,
    include_dev_deps: bool,
) -> Result<PackageGraph, String> {
    let mut builder = GraphBuilder {
        packages: Vec::new(),
        canon_to_id: HashMap::new(),
        visiting: HashSet::new(),
    };
    let root_id = PackageId(0);
    builder.packages.push(PackageSpec {
        id: root_id,
        name: pkg.pkg_name.clone(),
        source: Box::new(FsModuleSource {
            root_dir: entry_dir,
        }),
        deps: HashMap::new(),
    });
    // Mark current package directory as visiting so direct/indirect self-cycles via path deps are caught,
    // except explicit `mount_self_lib` (which mounts this package's own `lib.tril` under `pkg.pkg_name`).
    builder.visiting.insert(pkg.dir.clone());

    let mut root_deps = HashMap::new();
    for (alias, dep_val) in &pkg.manifest.dependencies {
        validate_dep_alias(alias, &pkg.pkg_name)?;
        let dep_dir = resolve_dep_dir(alias, dep_val, pkg)?;
        let dep_id = builder.resolve_dep_package(&dep_dir)?;
        root_deps.insert(alias.clone(), dep_id);
    }
    if include_dev_deps {
        for (alias, dep_val) in &pkg.manifest.dev_dependencies {
            validate_dep_alias(alias, &pkg.pkg_name)?;
            if root_deps.contains_key(alias) {
                return Err(format!(
                    "dev-dependency alias '{alias}' collides with `[dependencies]` in '{}'",
                    pkg.pkg_name
                ));
            }
            let dep_dir = resolve_dep_dir(alias, dep_val, pkg)?;
            let dep_id = builder.resolve_dep_package(&dep_dir)?;
            root_deps.insert(alias.clone(), dep_id);
        }
    }

    if mount_self_lib {
        if let Some((self_lib_root, _)) = find_lib_entry(&pkg.dir) {
            if root_deps.contains_key(&pkg.pkg_name) {
                return Err(format!(
                    "dependency alias '{}' collides with package's own name",
                    pkg.pkg_name
                ));
            }
            let self_lib_id = PackageId(builder.packages.len());
            // Self library can see the package's normal `[dependencies]`, not `[dev-dependencies]`.
            let self_lib_deps = root_deps
                .iter()
                .filter(|(k, _)| pkg.manifest.dependencies.contains_key(*k))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            builder.packages.push(PackageSpec {
                id: self_lib_id,
                name: pkg.pkg_name.clone(),
                source: Box::new(FsModuleSource {
                    root_dir: self_lib_root,
                }),
                deps: self_lib_deps,
            });
            root_deps.insert(pkg.pkg_name.clone(), self_lib_id);
        }
    }

    builder.packages[0].deps = root_deps;
    Ok(PackageGraph {
        root: root_id,
        packages: builder.packages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("trit-man-{tag}-{}-{stamp}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn manifest_resolves_workspace_target_diamond_deps_and_rejects_cycles() {
        let tmp = TempDir::new("ws");
        let ws = &tmp.0;
        let core_dir = ws.join("core");
        let a_dir = ws.join("lib_a");
        let b_dir = ws.join("lib_b");
        let app_dir = ws.join("app");
        for d in [&core_dir, &a_dir, &b_dir, &app_dir] {
            fs::create_dir_all(d.join("src")).unwrap();
        }
        fs::write(
            ws.join("trit.toml"),
            "[workspace]\nmembers = [\"core\", \"lib_a\", \"lib_b\", \"app\"]\n",
        )
        .unwrap();
        fs::write(
            core_dir.join("trit.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nkind = \"lib\"\n",
        )
        .unwrap();
        fs::write(
            core_dir.join("src").join("lib.tril"),
            "pub val K: i27 = 7\n",
        )
        .unwrap();

        for (dir, name) in [(&a_dir, "lib_a"), (&b_dir, "lib_b")] {
            fs::write(
                dir.join("trit.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\ncore = {{ path = \"../core\" }}\n"),
            )
            .unwrap();
            fs::write(
                dir.join("src").join("lib.tril"),
                "use core.K\npub func f() -> i27 { return K }\n",
            )
            .unwrap();
        }
        fs::write(
            app_dir.join("trit.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nkind = [\"bin\"]\n[dependencies]\nlib_a = { path = \"../lib_a\" }\nlib_b = { path = \"../lib_b\" }\n",
        )
        .unwrap();
        fs::write(
            app_dir.join("src").join("main.tril"),
            "func main() -> i27 { return 0 }\n",
        )
        .unwrap();

        let ctx = load_project_context(&app_dir.join("trit.toml")).unwrap();
        assert_eq!(
            fs::canonicalize(&ctx.target_dir).unwrap_or_else(|_| ctx.target_dir.clone()),
            fs::canonicalize(ws).unwrap().join("target")
        );
        let graph =
            build_package_graph_for_entry(&ctx.packages[0], app_dir.join("src"), false, false)
                .unwrap();
        // app (0), lib_a (1), core (2), lib_b (3) -> shared core appears once!
        assert_eq!(graph.packages.len(), 4);
        assert_eq!(
            graph.packages[1].deps["core"],
            graph.packages[3].deps["core"]
        );

        // Phase 2 `tlib` / `dyna` dependency emits clear spec reference error.
        fs::write(
            app_dir.join("trit.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\npre = { tlib = \"./pre.tlib\" }\n",
        )
        .unwrap();
        let ctx_tlib = load_project_context(&app_dir.join("trit.toml")).unwrap();
        let err =
            build_package_graph_for_entry(&ctx_tlib.packages[0], app_dir.join("src"), false, false)
                .err()
                .unwrap();
        assert!(err.contains("BTVM-Library-Specification.md"), "{err}");

        // Cycle detection across packages.
        fs::write(
            a_dir.join("trit.toml"),
            "[package]\nname = \"lib_a\"\nversion = \"0.1.0\"\n[dependencies]\nlib_b = { path = \"../lib_b\" }\n",
        )
        .unwrap();
        fs::write(
            b_dir.join("trit.toml"),
            "[package]\nname = \"lib_b\"\nversion = \"0.1.0\"\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
        )
        .unwrap();
        fs::write(
            app_dir.join("trit.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
        )
        .unwrap();
        let ctx_cyc = load_project_context(&app_dir.join("trit.toml")).unwrap();
        let cyc_err =
            build_package_graph_for_entry(&ctx_cyc.packages[0], app_dir.join("src"), false, false)
                .err()
                .unwrap();
        assert!(cyc_err.contains("circular package dependency"), "{cyc_err}");
    }
}
