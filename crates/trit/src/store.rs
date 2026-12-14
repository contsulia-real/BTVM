//! pnpm + Nix hybrid immutable content-addressed `.dyna` store and project view closure manager.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tril::DynaImage;
use tril::pkg_meta::{ContentHash, DynaNeed, PackageMeta, SemVer, VersionReq};

#[derive(Clone, Debug)]
pub struct StoredDyna {
    pub store_key: String,
    pub meta: PackageMeta,
    pub path: PathBuf,
    pub image: Arc<DynaImage>,
}

pub fn default_store_dir() -> Result<PathBuf, String> {
    if let Some(raw) = env::var_os("TRIT_STORE")
        && !raw.is_empty()
    {
        return Ok(PathBuf::from(raw));
    }
    let home = env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()))
        .ok_or_else(|| {
            "cannot determine global trit store directory (set TRIT_STORE, USERPROFILE, or HOME)"
                .to_string()
        })?;
    Ok(PathBuf::from(home).join(".trit").join("store"))
}

pub fn verify_dyna_bytes(bytes: &[u8]) -> Result<DynaImage, String> {
    let image = DynaImage::from_bytes(bytes).map_err(|e| format!("invalid .dyna image: {e}"))?;
    if image.meta.content_hash.is_zero() {
        return Err(format!(
            ".dyna library '{}' v{} is missing a finalized SHA-256 content hash",
            image.meta.name, image.meta.version
        ));
    }
    let actual = image
        .compute_content_hash()
        .map_err(|e| format!("failed to compute SHA-256 for '{}': {e}", image.meta.name))?;
    if actual != image.meta.content_hash {
        return Err(format!(
            "SHA-256 content hash mismatch for '{}' v{} (expected {}, computed {})",
            image.meta.name,
            image.meta.version,
            image.meta.content_hash.short_hex(),
            actual.short_hex()
        ));
    }
    Ok(image)
}

pub fn ingest_dyna(store_root: &Path, bytes: &[u8]) -> Result<StoredDyna, String> {
    let image = verify_dyna_bytes(bytes)?;
    let store_key = image.meta.store_key();
    let entry_dir = store_root.join(&store_key);
    let final_path = entry_dir.join(format!("{}.dyna", image.meta.name));

    fs::create_dir_all(&entry_dir)
        .map_err(|e| format!("failed to create store dir '{}': {e}", entry_dir.display()))?;

    let needs_write = match fs::read(&final_path) {
        Ok(existing) => existing != bytes,
        Err(_) => true,
    };
    if needs_write {
        let tmp_path = entry_dir.join(format!(
            ".tmp-{}-{}.dyna",
            std::process::id(),
            image.meta.name
        ));
        fs::write(&tmp_path, bytes).map_err(|e| {
            format!(
                "failed to write temp store file '{}': {e}",
                tmp_path.display()
            )
        })?;
        if final_path.exists() {
            let _ = fs::remove_file(&final_path);
        }
        if let Err(rename_err) = fs::rename(&tmp_path, &final_path) {
            if let Err(copy_err) = fs::copy(&tmp_path, &final_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "failed to finalize store entry '{}' (rename: {rename_err}; copy: {copy_err})",
                    final_path.display()
                ));
            }
            let _ = fs::remove_file(&tmp_path);
        }
    }

    Ok(StoredDyna {
        store_key,
        meta: image.meta.clone(),
        path: final_path,
        image: Arc::new(image),
    })
}

pub fn list_store(store_root: &Path) -> Result<Vec<StoredDyna>, String> {
    if !store_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    let dir_entries = fs::read_dir(store_root)
        .map_err(|e| format!("failed to scan store '{}': {e}", store_root.display()))?;
    for dir_entry in dir_entries.flatten() {
        let dir_path = dir_entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let Some(store_key) = dir_path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Ok(files) = fs::read_dir(&dir_path) else {
            continue;
        };
        for file_entry in files.flatten() {
            let file_path = file_entry.path();
            if !file_path.is_file()
                || file_path.extension().and_then(|e| e.to_str()) != Some("dyna")
            {
                continue;
            }
            if let Ok(bytes) = fs::read(&file_path)
                && let Ok(image) = verify_dyna_bytes(&bytes)
            {
                entries.push(StoredDyna {
                    store_key: store_key.clone(),
                    meta: image.meta.clone(),
                    path: file_path,
                    image: Arc::new(image),
                });
            }
        }
    }
    entries.sort_by(|a, b| {
        a.meta
            .name
            .cmp(&b.meta.name)
            .then_with(|| a.meta.version.cmp(&b.meta.version))
            .then_with(|| a.store_key.cmp(&b.store_key))
    });
    Ok(entries)
}

/// Strictly validates every entry inside `store_root`, failing if corrupted or malformed entries exist.
pub fn verify_store(store_root: &Path) -> Result<Vec<StoredDyna>, String> {
    if !store_root.is_dir() {
        return Ok(Vec::new());
    }
    let dir_entries = fs::read_dir(store_root)
        .map_err(|e| format!("failed to scan store '{}': {e}", store_root.display()))?;
    let mut verified = Vec::new();
    let mut errors = Vec::new();
    for entry_res in dir_entries {
        let dir_entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                errors.push(format!("failed reading directory entry: {e}"));
                continue;
            }
        };
        let dir_path = dir_entry.path();
        let Some(store_key) = dir_path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            errors.push(format!("non-UTF8 store entry '{}'", dir_path.display()));
            continue;
        };
        if !dir_path.is_dir() {
            errors.push(format!(
                "unexpected file in store root: '{}'",
                dir_path.display()
            ));
            continue;
        }
        let files = match fs::read_dir(&dir_path) {
            Ok(f) => f,
            Err(e) => {
                errors.push(format!(
                    "cannot open store entry '{}': {e}",
                    dir_path.display()
                ));
                continue;
            }
        };
        let mut dyna_count = 0usize;
        for file_res in files {
            let Ok(file_entry) = file_res else {
                errors.push(format!("cannot read file in '{}'", dir_path.display()));
                continue;
            };
            let file_path = file_entry.path();
            if !file_path.is_file()
                || file_path.extension().and_then(|e| e.to_str()) != Some("dyna")
            {
                errors.push(format!("unexpected entry '{}'", file_path.display()));
                continue;
            }
            dyna_count += 1;
            let bytes = match fs::read(&file_path) {
                Ok(b) => b,
                Err(e) => {
                    errors.push(format!("cannot read '{}': {e}", file_path.display()));
                    continue;
                }
            };
            let image = match verify_dyna_bytes(&bytes) {
                Ok(img) => img,
                Err(e) => {
                    errors.push(format!("{}: {e}", file_path.display()));
                    continue;
                }
            };
            let expected_key = image.meta.store_key();
            if expected_key != store_key {
                errors.push(format!(
                    "store key mismatch for '{}': dir is '{}', expected '{}'",
                    file_path.display(),
                    store_key,
                    expected_key
                ));
                continue;
            }
            let expected_name = format!("{}.dyna", image.meta.name);
            let actual_name = file_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if actual_name != expected_name {
                errors.push(format!(
                    "filename mismatch in '{}': expected '{}', found '{}'",
                    dir_path.display(),
                    expected_name,
                    actual_name
                ));
                continue;
            }
            verified.push(StoredDyna {
                store_key: store_key.clone(),
                meta: image.meta.clone(),
                path: file_path,
                image: Arc::new(image),
            });
        }
        if dyna_count == 0 {
            errors.push(format!("empty store directory '{}'", dir_path.display()));
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "store verification failed ({} issue(s)):\n  - {}",
            errors.len(),
            errors.join("\n  - ")
        ));
    }
    verified.sort_by(|a, b| {
        a.meta
            .name
            .cmp(&b.meta.name)
            .then_with(|| a.meta.version.cmp(&b.meta.version))
            .then_with(|| a.store_key.cmp(&b.store_key))
    });
    Ok(verified)
}

/// Removes unreferenced store directories not present in `keep_keys`.
/// Returns `(removed_keys, kept_count)`.
pub fn gc_store(
    store_root: &Path,
    keep_keys: &HashSet<String>,
) -> Result<(Vec<String>, usize), String> {
    if !store_root.is_dir() {
        return Ok((Vec::new(), 0));
    }
    let dir_entries = fs::read_dir(store_root)
        .map_err(|e| format!("failed to scan store '{}': {e}", store_root.display()))?;
    let mut removed = Vec::new();
    let mut kept = 0usize;
    for entry_res in dir_entries {
        let dir_entry = entry_res.map_err(|e| {
            format!(
                "failed reading store entry in '{}': {e}",
                store_root.display()
            )
        })?;
        let dir_path = dir_entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let Some(key) = dir_path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if keep_keys.contains(&key) {
            kept += 1;
        } else {
            fs::remove_dir_all(&dir_path).map_err(|e| {
                format!("failed to remove store entry '{}': {e}", dir_path.display())
            })?;
            removed.push(key);
        }
    }
    removed.sort();
    Ok((removed, kept))
}

pub fn resolve_dyna(
    store_root: &Path,
    name: &str,
    req: &VersionReq,
    preferred_hash: ContentHash,
) -> Result<Option<StoredDyna>, String> {
    let all = list_store(store_root)?;
    Ok(pick_best_stored(&all, name, req, preferred_hash))
}

pub fn pick_best_stored(
    candidates: &[StoredDyna],
    name: &str,
    req: &VersionReq,
    preferred_hash: ContentHash,
) -> Option<StoredDyna> {
    let mut matches: Vec<&StoredDyna> = candidates
        .iter()
        .filter(|c| c.meta.name == name && req.matches(&c.meta.version))
        .collect();
    if matches.is_empty() {
        return None;
    }
    if !preferred_hash.is_zero()
        && let Some(exact) = matches
            .iter()
            .find(|c| c.meta.content_hash == preferred_hash)
    {
        return Some((*exact).clone());
    }
    matches.sort_by(|a, b| {
        b.meta
            .version
            .cmp(&a.meta.version)
            .then_with(|| a.store_key.cmp(&b.store_key))
    });
    Some(matches[0].clone())
}

pub fn link_into_view(stored: &StoredDyna, view_dir: &Path) -> Result<PathBuf, String> {
    let dest_dir = view_dir.join(&stored.store_key);
    fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("failed to create view dir '{}': {e}", dest_dir.display()))?;
    let dest = dest_dir.join(format!("{}.dyna", stored.meta.name));
    if dest.is_file() {
        if let Ok(existing) = fs::read(&dest)
            && let Ok(existing_img) = verify_dyna_bytes(&existing)
            && existing_img.meta == stored.meta
        {
            return Ok(dest);
        }
        let _ = fs::remove_file(&dest);
    }
    if fs::hard_link(&stored.path, &dest).is_err() {
        fs::copy(&stored.path, &dest).map_err(|e| {
            format!(
                "failed to link '{}' into '{}': {e}",
                stored.path.display(),
                dest.display()
            )
        })?;
    }
    Ok(dest)
}

/// Synchronizes an isolated pnpm+Nix style `.dyna` view directory (`<target>/tril/dyna`)
/// containing only the exact `(store_key, name.dyna)` entries required by the build closure.
pub fn sync_project_view(view_dir: &Path, closure: &[StoredDyna]) -> Result<(), String> {
    fs::create_dir_all(view_dir)
        .map_err(|e| format!("failed to create '{}': {e}", view_dir.display()))?;
    let keep_keys: HashSet<&str> = closure.iter().map(|s| s.store_key.as_str()).collect();
    if let Ok(entries) = fs::read_dir(view_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir()
                && let Some(key) = p.file_name().and_then(|n| n.to_str())
                && !keep_keys.contains(key)
            {
                let _ = fs::remove_dir_all(&p);
            }
        }
    }
    for item in closure {
        link_into_view(item, view_dir)?;
    }
    Ok(())
}

/// Resolves a `.dyna` `DynaNeed` against ordered store/dir search paths plus global `Store`.
pub fn resolve_need_across_paths(
    need: &DynaNeed,
    search_dirs: &[PathBuf],
    global_store: Option<&Path>,
) -> Result<Option<StoredDyna>, String> {
    let req = VersionReq::parse(&need.version_req)?;
    let mut candidates = Vec::new();
    let mut seen_paths = HashSet::new();

    for dir in search_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(stored) = list_store(dir) {
            for s in stored {
                if seen_paths.insert(s.path.clone()) {
                    candidates.push(s);
                }
            }
        }
        if let Ok(files) = fs::read_dir(dir) {
            for entry in files.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("dyna")
                    && seen_paths.insert(p.clone())
                    && let Ok(bytes) = fs::read(&p)
                    && let Ok(img) = DynaImage::from_bytes(&bytes)
                {
                    let hash_ok = if img.meta.content_hash.is_zero() {
                        false
                    } else {
                        img.compute_content_hash()
                            .is_ok_and(|h| h == img.meta.content_hash)
                    };
                    if hash_ok {
                        candidates.push(StoredDyna {
                            store_key: img.meta.store_key(),
                            meta: img.meta.clone(),
                            path: p,
                            image: Arc::new(img),
                        });
                    }
                }
            }
        }
    }

    if let Some(best) = pick_best_stored(&candidates, &need.name, &req, need.preferred_hash) {
        return Ok(Some(best));
    }

    if let Some(store_root) = global_store {
        if let Some(found) = resolve_dyna(store_root, &need.name, &req, need.preferred_hash)? {
            return Ok(Some(found));
        }
        return crate::official::provision_official_dyna(store_root, &need.name, &req);
    }

    Ok(None)
}

/// Collects the transitive `.dyna` closure starting from seed `StoredDyna` entries and root `DynaNeed`s.
pub fn collect_dyna_closure(
    seeds: &[StoredDyna],
    extra_needs: &[DynaNeed],
    search_dirs: &[PathBuf],
    store_root: &Path,
) -> Result<Vec<StoredDyna>, String> {
    let mut visited: BTreeMap<String, StoredDyna> = BTreeMap::new();
    let mut queue: Vec<DynaNeed> = Vec::new();

    for s in seeds {
        if !visited.contains_key(&s.store_key) {
            visited.insert(s.store_key.clone(), s.clone());
            queue.extend(s.image.dyna_needs.iter().cloned());
        }
    }
    queue.extend(extra_needs.iter().cloned());

    while let Some(need) = queue.pop() {
        let Some(resolved) = resolve_need_across_paths(&need, search_dirs, Some(store_root))?
        else {
            return Err(format!(
                "missing dynamic dependency '{}' ({}) in local search dirs and store '{}'",
                need.name,
                need.version_req,
                store_root.display()
            ));
        };
        if !visited.contains_key(&resolved.store_key) {
            queue.extend(resolved.image.dyna_needs.iter().cloned());
            visited.insert(resolved.store_key.clone(), resolved);
        }
    }

    let _ = SemVer::ZERO_ONE_ZERO;
    Ok(visited.into_values().collect())
}
