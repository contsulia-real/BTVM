//! Dependency graph resolution across path, `.tlib`, `.dyna`, and global `Store` entries.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tril::module::FsModuleSource;
use tril::pkg_meta::{ContentHash, DynaNeed, SemVer, VersionReq};
use tril::tlib_source::{DynaModuleSource, TlibModuleSource};
use tril::{DynaImage, PackageGraph, PackageId, PackageSpec, TlibArchive};

use crate::cache::package_fingerprint;
use crate::lockfile::{
    LockedNeed, LockedPackage, pick_locked_hash, preferred_hashes_from_lockfile, read_lockfile,
};
use crate::store::{StoredDyna, default_store_dir, ingest_dyna, resolve_dyna, verify_dyna_bytes};

use super::{
    DepTarget, LoadedPackage, TargetKind, find_lib_entry, load_single_package, resolve_dep_target,
    validate_dep_alias,
};

mod cache_deps;
pub use cache_deps::BuildCacheCtx;
use cache_deps::{
    load_or_build_dep_dyna, load_or_build_dep_tlib, locked_tlib_from_archive,
    should_cache_dep_as_tlib,
};

#[derive(Clone, Debug, Default)]
pub struct GraphBuildReport {
    pub stored_dynas: Vec<StoredDyna>,
    pub locked_packages: Vec<LockedPackage>,
    pub root_dyna_needs: Vec<DynaNeed>,
    pub dep_fingerprints: Vec<(String, String)>,
}

struct GraphBuilder<'a, 'b> {
    packages: Vec<PackageSpec>,
    canon_to_id: HashMap<PathBuf, PackageId>,
    store_to_id: HashMap<String, PackageId>,
    pkg_fps: HashMap<PackageId, String>,
    visiting: HashSet<PathBuf>,
    emit_dyna_dir: Option<PathBuf>,
    store_root: Option<PathBuf>,
    locked_hashes: HashMap<String, Vec<(SemVer, ContentHash)>>,
    cache_ctx: Option<&'a mut BuildCacheCtx<'b>>,
    report: GraphBuildReport,
}

impl<'a, 'b> GraphBuilder<'a, 'b> {
    fn new(
        emit_dyna_dir: Option<&Path>,
        lockfile_root: Option<&Path>,
        cache_ctx: Option<&'a mut BuildCacheCtx<'b>>,
    ) -> Result<Self, String> {
        let locked_hashes = if let Some(root) = lockfile_root
            && let Some(lock) = read_lockfile(&root.join("trit.lock"))?
        {
            preferred_hashes_from_lockfile(&lock)
        } else {
            HashMap::new()
        };
        let store_root = default_store_dir().ok();
        Ok(Self {
            packages: Vec::new(),
            canon_to_id: HashMap::new(),
            store_to_id: HashMap::new(),
            pkg_fps: HashMap::new(),
            visiting: HashSet::new(),
            emit_dyna_dir: emit_dyna_dir.map(Path::to_path_buf),
            store_root,
            locked_hashes,
            cache_ctx,
            report: GraphBuildReport::default(),
        })
    }

    fn require_store_root(&mut self) -> Result<PathBuf, String> {
        if let Some(root) = &self.store_root {
            return Ok(root.clone());
        }
        let root = default_store_dir()?;
        self.store_root = Some(root.clone());
        Ok(root)
    }

    fn record_dyna_artifact(
        &mut self,
        image: &DynaImage,
        bytes: &[u8],
        path: &Path,
        source: &str,
    ) -> Result<(), String> {
        let needs = image
            .dyna_needs
            .iter()
            .map(|n| LockedNeed {
                name: n.name.clone(),
                version_req: n.version_req.clone(),
                sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
            })
            .collect();

        if self.emit_dyna_dir.is_some()
            && !image.meta.content_hash.is_zero()
            && let Ok(store_root) = self.require_store_root()
        {
            let stored = ingest_dyna(&store_root, bytes)?;
            self.report.stored_dynas.push(stored.clone());
            self.report.locked_packages.push(LockedPackage {
                name: image.meta.name.clone(),
                version: image.meta.version.to_string(),
                kind: "dyna".into(),
                sha256: image.meta.content_hash.to_hex(),
                store_key: Some(stored.store_key),
                source: source.to_string(),
                needs,
            });
            return Ok(());
        }

        if !image.meta.content_hash.is_zero() {
            let store_key = image.meta.store_key();
            self.report.stored_dynas.push(StoredDyna {
                store_key: store_key.clone(),
                meta: image.meta.clone(),
                path: path.to_path_buf(),
                image: Arc::new(image.clone()),
            });
            self.report.locked_packages.push(LockedPackage {
                name: image.meta.name.clone(),
                version: image.meta.version.to_string(),
                kind: "dyna".into(),
                sha256: image.meta.content_hash.to_hex(),
                store_key: Some(store_key),
                source: source.to_string(),
                needs,
            });
        }
        Ok(())
    }

    fn resolve_dep(
        &mut self,
        dep_name: &str,
        target: DepTarget,
    ) -> Result<Option<PackageId>, String> {
        match target {
            DepTarget::Path {
                dir,
                version_req,
                pkg_override,
            } => {
                let id =
                    self.resolve_dep_package(&dir, version_req.as_ref(), pkg_override.as_deref())?;
                if let Some(fp) = self.pkg_fps.get(&id).cloned() {
                    self.report
                        .dep_fingerprints
                        .push((dep_name.to_string(), fp));
                }
                Ok(Some(id))
            }
            DepTarget::Tlib { file, version_req } => self
                .resolve_tlib_package(dep_name, &file, version_req.as_ref())
                .map(Some),
            DepTarget::Dyna { file, version_req } => self
                .resolve_dyna_package(dep_name, &file, version_req.as_ref())
                .map(Some),
            DepTarget::Store { pkg_name, req } => self
                .resolve_store_package(dep_name, &pkg_name, &req)
                .map(Some),
        }
    }

    fn resolve_store_package(
        &mut self,
        dep_alias: &str,
        pkg_name: &str,
        req: &VersionReq,
    ) -> Result<PackageId, String> {
        let store_root = self.require_store_root()?;
        let preferred = pick_locked_hash(&self.locked_hashes, pkg_name, req);
        let stored = match resolve_dyna(&store_root, pkg_name, req, preferred)? {
            Some(s) => s,
            None => match crate::official::provision_official_dyna(&store_root, pkg_name, req)? {
                Some(s) => s,
                None => {
                    return Err(format!(
                        "dependency '{dep_alias}' ({pkg_name} {}) not found in trit store '{}'; add a matching `.dyna` via `trit store add <file.dyna>` or specify `path = \"...\"`",
                        req.as_str(),
                        store_root.display()
                    ));
                }
            },
        };
        let cache_key = format!("{dep_alias}::{}", stored.store_key);
        if let Some(&id) = self.store_to_id.get(&cache_key) {
            self.report
                .dep_fingerprints
                .push((dep_alias.to_string(), stored.meta.content_hash.to_hex()));
            return Ok(id);
        }
        let needs = stored
            .image
            .dyna_needs
            .iter()
            .map(|n| LockedNeed {
                name: n.name.clone(),
                version_req: n.version_req.clone(),
                sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
            })
            .collect();
        self.report.stored_dynas.push(stored.clone());
        self.report.locked_packages.push(LockedPackage {
            name: stored.meta.name.clone(),
            version: stored.meta.version.to_string(),
            kind: "dyna".into(),
            sha256: stored.meta.content_hash.to_hex(),
            store_key: Some(stored.store_key.clone()),
            source: "store".into(),
            needs,
        });
        let id = PackageId(self.packages.len());
        let fp = stored.meta.content_hash.to_hex();
        self.pkg_fps.insert(id, fp.clone());
        self.report
            .dep_fingerprints
            .push((dep_alias.to_string(), fp));
        self.store_to_id.insert(cache_key, id);
        self.packages.push(PackageSpec {
            id,
            name: dep_alias.to_string(),
            source: Box::new(DynaModuleSource::with_version_req(
                dep_alias,
                Some(req.as_str().to_string()),
                &stored.image,
            )),
            deps: HashMap::new(),
            tlib_archive: None,
        });
        Ok(id)
    }

    fn resolve_dyna_package(
        &mut self,
        dep_name: &str,
        canon_file: &Path,
        version_req: Option<&VersionReq>,
    ) -> Result<PackageId, String> {
        let req_str = version_req.map(|r| r.as_str().to_string());
        let bytes = fs::read(canon_file).map_err(|e| {
            format!(
                "failed to read `.dyna` dependency '{dep_name}' ('{}'): {e}",
                canon_file.display()
            )
        })?;
        let image = if let Ok(verified) = verify_dyna_bytes(&bytes) {
            verified
        } else {
            let parsed = DynaImage::from_bytes(&bytes).map_err(|e| {
                format!(
                    "invalid `.dyna` image for dependency '{dep_name}' ('{}'): {e}",
                    canon_file.display()
                )
            })?;
            if !parsed.meta.content_hash.is_zero() {
                return Err(format!(
                    "corrupted SHA-256 content hash in `.dyna` dependency '{dep_name}' ('{}')",
                    canon_file.display()
                ));
            }
            parsed
        };
        if let Some(req) = version_req
            && !req.matches(&image.meta.version)
        {
            return Err(format!(
                "`.dyna` dependency '{dep_name}' ('{}') has version {} which does not satisfy '{}'",
                canon_file.display(),
                image.meta.version,
                req.as_str()
            ));
        }
        let cache_key = format!("{dep_name}::{}", canon_file.display());
        if let Some(&id) = self.store_to_id.get(&cache_key) {
            self.report
                .dep_fingerprints
                .push((dep_name.to_string(), image.meta.content_hash.to_hex()));
            return Ok(id);
        }
        let needs = image
            .dyna_needs
            .iter()
            .map(|n| LockedNeed {
                name: n.name.clone(),
                version_req: n.version_req.clone(),
                sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
            })
            .collect();
        self.report
            .root_dyna_needs
            .extend(image.dyna_needs.iter().cloned());
        self.report.locked_packages.push(LockedPackage {
            name: image.meta.name.clone(),
            version: image.meta.version.to_string(),
            kind: "dyna".into(),
            sha256: image.meta.content_hash.to_hex(),
            store_key: (!image.meta.content_hash.is_zero()).then(|| image.meta.store_key()),
            source: format!("dyna:{}", canon_file.display()),
            needs,
        });
        let id = PackageId(self.packages.len());
        let fp = image.meta.content_hash.to_hex();
        self.pkg_fps.insert(id, fp.clone());
        self.report
            .dep_fingerprints
            .push((dep_name.to_string(), fp));
        self.store_to_id.insert(cache_key, id);
        self.canon_to_id.insert(canon_file.to_path_buf(), id);
        self.packages.push(PackageSpec {
            id,
            name: dep_name.to_string(),
            source: Box::new(DynaModuleSource::with_version_req(
                dep_name, req_str, &image,
            )),
            deps: HashMap::new(),
            tlib_archive: None,
        });
        Ok(id)
    }

    fn compile_loaded_dyna(
        &mut self,
        loaded: &LoadedPackage,
        alias_name: &str,
        lib_root: PathBuf,
        lib_entry: &Path,
        version_req: Option<&VersionReq>,
    ) -> Result<(PackageSpec, String), String> {
        let req_str = version_req.map(|r| r.as_str().to_string());
        let (image, bytes, fp, sub_report) = load_or_build_dep_dyna(
            loaded,
            lib_root,
            lib_entry,
            self.emit_dyna_dir.as_deref(),
            self.cache_ctx.as_deref_mut(),
        )?;

        let runtime_name = format!("{}.dyna", loaded.pkg_name);
        let artifact_path = loaded.dir.join(&runtime_name);

        for s in sub_report.stored_dynas {
            self.report.stored_dynas.push(s);
        }
        for l in sub_report.locked_packages {
            self.report.locked_packages.push(l);
        }
        for n in sub_report.root_dyna_needs {
            self.report.root_dyna_needs.push(n);
        }
        self.record_dyna_artifact(
            &image,
            &bytes,
            &artifact_path,
            &format!("path:{}", loaded.dir.display()),
        )?;

        let id = PackageId(self.packages.len());
        Ok((
            PackageSpec {
                id,
                name: alias_name.to_string(),
                source: Box::new(DynaModuleSource::with_version_req(
                    alias_name, req_str, &image,
                )),
                deps: HashMap::new(),
                tlib_archive: None,
            },
            fp,
        ))
    }

    fn resolve_tlib_package(
        &mut self,
        dep_name: &str,
        canon_file: &Path,
        version_req: Option<&VersionReq>,
    ) -> Result<PackageId, String> {
        if let Some(&id) = self.canon_to_id.get(canon_file) {
            if let Some(fp) = self.pkg_fps.get(&id).cloned() {
                self.report
                    .dep_fingerprints
                    .push((dep_name.to_string(), fp));
            }
            return Ok(id);
        }
        let bytes = fs::read(canon_file).map_err(|e| {
            format!(
                "failed to read `.tlib` dependency '{dep_name}' ('{}'): {e}",
                canon_file.display()
            )
        })?;
        let archive = TlibArchive::from_bytes(&bytes).map_err(|e| {
            format!(
                "invalid `.tlib` archive for dependency '{dep_name}' ('{}'): {e}",
                canon_file.display()
            )
        })?;
        if let Some(req) = version_req
            && !req.matches(&archive.meta.version)
        {
            return Err(format!(
                "`.tlib` dependency '{dep_name}' ('{}') has version {} which does not satisfy '{}'",
                canon_file.display(),
                archive.meta.version,
                req.as_str()
            ));
        }
        let needs = archive
            .dyna_needs
            .iter()
            .map(|n| LockedNeed {
                name: n.name.clone(),
                version_req: n.version_req.clone(),
                sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
            })
            .collect();
        self.report.locked_packages.push(LockedPackage {
            name: archive.meta.name.clone(),
            version: archive.meta.version.to_string(),
            kind: "tlib".into(),
            sha256: archive.meta.content_hash.to_hex(),
            store_key: None,
            source: format!("tlib:{}", canon_file.display()),
            needs,
        });
        let fp = archive.meta.content_hash.to_hex();
        let arc = Arc::new(archive);
        let id = PackageId(self.packages.len());
        self.pkg_fps.insert(id, fp.clone());
        self.report
            .dep_fingerprints
            .push((dep_name.to_string(), fp));
        self.canon_to_id.insert(canon_file.to_path_buf(), id);
        self.packages.push(PackageSpec {
            id,
            name: dep_name.to_string(),
            source: Box::new(TlibModuleSource::new(dep_name, &arc)),
            deps: HashMap::new(),
            tlib_archive: Some(arc),
        });
        Ok(id)
    }

    fn resolve_dep_package(
        &mut self,
        pkg_dir: &Path,
        version_req: Option<&VersionReq>,
        pkg_override: Option<&str>,
    ) -> Result<PackageId, String> {
        let canon = super::canonical_dir(pkg_dir)?;
        if self.visiting.contains(&canon) {
            return Err(format!(
                "circular package dependency involving '{}'",
                canon.display()
            ));
        }
        let manifest_path = canon.join("trit.toml");
        if !manifest_path.is_file() {
            return Err(format!(
                "dependency at '{}' is missing `trit.toml`",
                canon.display()
            ));
        }
        let loaded = load_single_package(&manifest_path)?;
        if let Some(expected) = pkg_override
            && loaded.pkg_name != expected
        {
            return Err(format!(
                "dependency package mismatch at '{}': expected '{expected}', found '{}'",
                canon.display(),
                loaded.pkg_name
            ));
        }
        if let Some(req) = version_req
            && !req.matches(&loaded.semver)
        {
            return Err(format!(
                "path dependency '{}' ({}) has version {} which does not satisfy '{}'",
                loaded.pkg_name,
                canon.display(),
                loaded.semver,
                req.as_str()
            ));
        }
        if let Some(&id) = self.canon_to_id.get(&canon) {
            return Ok(id);
        }
        self.visiting.insert(canon.clone());
        let Some((lib_root, lib_entry)) = find_lib_entry(&canon) else {
            return Err(format!(
                "dependency package '{}' at '{}' is missing `src/lib.tril` (or `lib.tril`)",
                loaded.pkg_name,
                canon.display()
            ));
        };

        if loaded.kinds == [TargetKind::Dyna] {
            let pkg_name = loaded.pkg_name.clone();
            let (spec, fp) =
                self.compile_loaded_dyna(&loaded, &pkg_name, lib_root, &lib_entry, version_req)?;
            let id = spec.id;
            self.pkg_fps.insert(id, fp);
            self.canon_to_id.insert(canon.clone(), id);
            self.packages.push(spec);
            self.visiting.remove(&canon);
            return Ok(id);
        }

        let id = PackageId(self.packages.len());
        self.canon_to_id.insert(canon.clone(), id);
        self.packages.push(PackageSpec {
            id,
            name: loaded.pkg_name.clone(),
            source: Box::new(FsModuleSource {
                root_dir: lib_root.clone(),
            }),
            deps: HashMap::new(),
            tlib_archive: None,
        });

        let mut dep_map = HashMap::new();
        let mut sub_dep_fps = Vec::new();
        for (alias, dep_val) in &loaded.manifest.dependencies {
            validate_dep_alias(alias, &loaded.pkg_name)?;
            let target = resolve_dep_target(alias, dep_val, &loaded)?;
            if let Some(dep_id) = self.resolve_dep(alias, target)? {
                if let Some(fp) = self.pkg_fps.get(&dep_id) {
                    sub_dep_fps.push((alias.clone(), fp.clone()));
                }
                dep_map.insert(alias.clone(), dep_id);
            }
        }
        self.packages[id.0].deps = dep_map;
        let emit_dyna_dir = self.emit_dyna_dir.clone();
        if let Some(cache_ctx) = self.cache_ctx.as_deref_mut()
            && cache_ctx.use_dep_cache
            && should_cache_dep_as_tlib(&loaded)
        {
            let (arc, fp, sub_report) = load_or_build_dep_tlib(
                &loaded,
                &lib_root,
                &lib_entry,
                &sub_dep_fps,
                emit_dyna_dir.as_deref(),
                cache_ctx,
            )?;
            self.report.stored_dynas.extend(sub_report.stored_dynas);
            self.report
                .locked_packages
                .extend(sub_report.locked_packages);
            self.report
                .root_dyna_needs
                .extend(sub_report.root_dyna_needs);
            self.report.locked_packages.push(locked_tlib_from_archive(
                &arc,
                format!("path:{}", canon.display()),
            ));
            self.packages[id.0].source = Box::new(TlibModuleSource::new(&loaded.pkg_name, &arc));
            self.packages[id.0].tlib_archive = Some(arc);
            self.pkg_fps.insert(id, fp);
        } else {
            let std_fp = self.cache_ctx.as_ref().map_or("", |c| c.std_fp.as_str());
            let fp = package_fingerprint(
                &loaded.dir,
                &loaded.pkg_name,
                loaded.semver,
                &[],
                &sub_dep_fps,
                std_fp,
                "src",
            )?;
            self.pkg_fps.insert(id, fp);
        }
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
    build_package_graph_for_entry_with_emit(pkg, entry_dir, mount_self_lib, include_dev_deps, None)
}

pub fn build_package_graph_for_entry_with_emit(
    pkg: &LoadedPackage,
    entry_dir: PathBuf,
    mount_self_lib: bool,
    include_dev_deps: bool,
    emit_dyna_dir: Option<&Path>,
) -> Result<PackageGraph, String> {
    build_package_graph_with_report(
        pkg,
        entry_dir,
        mount_self_lib,
        include_dev_deps,
        emit_dyna_dir,
        None,
    )
    .map(|(graph, _)| graph)
}

pub fn build_package_graph_with_report(
    pkg: &LoadedPackage,
    entry_dir: PathBuf,
    mount_self_lib: bool,
    include_dev_deps: bool,
    emit_dyna_dir: Option<&Path>,
    lockfile_root: Option<&Path>,
) -> Result<(PackageGraph, GraphBuildReport), String> {
    build_package_graph_cached_with_cache(
        pkg,
        entry_dir,
        mount_self_lib,
        include_dev_deps,
        emit_dyna_dir,
        lockfile_root,
        None,
    )
}

pub fn build_package_graph_cached_with_cache(
    pkg: &LoadedPackage,
    entry_dir: PathBuf,
    mount_self_lib: bool,
    include_dev_deps: bool,
    emit_dyna_dir: Option<&Path>,
    lockfile_root: Option<&Path>,
    cache_ctx: Option<&mut BuildCacheCtx<'_>>,
) -> Result<(PackageGraph, GraphBuildReport), String> {
    let std_tlib = cache_ctx.as_ref().and_then(|c| c.std_tlib.clone());
    let mut builder = GraphBuilder::new(emit_dyna_dir, lockfile_root, cache_ctx)?;
    let root_id = PackageId(0);
    builder.packages.push(PackageSpec {
        id: root_id,
        name: pkg.pkg_name.clone(),
        source: Box::new(FsModuleSource {
            root_dir: entry_dir,
        }),
        deps: HashMap::new(),
        tlib_archive: None,
    });
    builder.visiting.insert(pkg.dir.clone());

    let mut root_deps = HashMap::new();
    for (alias, dep_val) in &pkg.manifest.dependencies {
        validate_dep_alias(alias, &pkg.pkg_name)?;
        let target = resolve_dep_target(alias, dep_val, pkg)?;
        if let Some(dep_id) = builder.resolve_dep(alias, target)? {
            root_deps.insert(alias.clone(), dep_id);
        }
    }
    if include_dev_deps {
        for (alias, dep_val) in &pkg.manifest.dev_dependencies {
            validate_dep_alias(alias, &pkg.pkg_name)?;
            if pkg.manifest.dependencies.contains_key(alias) {
                return Err(format!(
                    "dev-dependency alias '{alias}' collides with `[dependencies]` in '{}'",
                    pkg.pkg_name
                ));
            }
            let target = resolve_dep_target(alias, dep_val, pkg)?;
            if let Some(dep_id) = builder.resolve_dep(alias, target)? {
                root_deps.insert(alias.clone(), dep_id);
            }
        }
    }

    if mount_self_lib && let Some((self_lib_root, self_lib_entry)) = find_lib_entry(&pkg.dir) {
        if root_deps.contains_key(&pkg.pkg_name) {
            return Err(format!(
                "dependency alias '{}' collides with package's own name",
                pkg.pkg_name
            ));
        }
        let self_lib_id = PackageId(builder.packages.len());
        if pkg.kinds == [TargetKind::Dyna] {
            let (spec, _fp) = builder.compile_loaded_dyna(
                pkg,
                &pkg.pkg_name,
                self_lib_root,
                &self_lib_entry,
                None,
            )?;
            builder.packages.push(spec);
        } else {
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
                tlib_archive: None,
            });
        }
        root_deps.insert(pkg.pkg_name.clone(), self_lib_id);
    }

    builder.packages[0].deps = root_deps;
    let graph = PackageGraph {
        root: root_id,
        packages: builder.packages,
        std_tlib,
    };
    Ok((graph, builder.report))
}
