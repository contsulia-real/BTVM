//! Incremental compilation fingerprinting and on-disk build cache for `trit`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tril::TlibArchive;
use tril::pkg_meta::{ContentHash, DynaNeed, SemVer, sha256};

use crate::lockfile::LockedPackage;
use crate::store::{StoredDyna, verify_dyna_bytes};

#[derive(Clone, Copy, Debug)]
pub struct BuildOptions {
    pub use_cache: bool,
    pub use_std_cache: bool,
    pub use_lockfile: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            use_cache: true,
            use_std_cache: true,
            use_lockfile: true,
        }
    }
}

#[derive(Default)]
pub struct DepCache {
    pub tlibs: HashMap<String, Arc<TlibArchive>>,
    pub dynas: HashMap<String, StoredDyna>,
    pub fps: HashMap<PathBuf, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedOutput {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedDynaRef {
    pub path: String,
    pub store_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedNeed {
    pub name: String,
    pub version_req: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TargetCacheRecord {
    pub version: u32,
    pub input_fp: String,
    #[serde(default)]
    pub outputs: Vec<CachedOutput>,
    #[serde(default)]
    pub locked: Vec<LockedPackage>,
    #[serde(default)]
    pub stored_dynas: Vec<CachedDynaRef>,
    #[serde(default)]
    pub extra_needs: Vec<CachedNeed>,
}

pub fn default_cache_dir(fallback_target: &Path) -> PathBuf {
    if let Some(raw) = env::var_os("TRIT_CACHE")
        && !raw.is_empty()
    {
        return PathBuf::from(raw);
    }
    if let Some(home) = env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()))
    {
        return PathBuf::from(home).join(".trit").join("cache");
    }
    fallback_target.join("tril").join("cache")
}

pub fn sanitize_cache_key(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    if let Err(rename_err) = fs::rename(&tmp, path) {
        if let Err(copy_err) = fs::copy(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "failed to finalize '{}' (rename: {rename_err}; copy: {copy_err})",
                path.display()
            ));
        }
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

fn collect_tril_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|de| de.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_tril_files(&p, out);
        } else if p.is_file() && p.extension().is_some_and(|e| e == "tril") {
            out.push(p);
        }
    }
}

pub fn package_fingerprint(
    pkg_dir: &Path,
    pkg_name: &str,
    semver: SemVer,
    extra_files: &[&Path],
    dep_fps: &[(String, String)],
    std_fp: &str,
    mode_tag: &str,
) -> Result<String, String> {
    let mut buf = Vec::from(&b"trit-incr-v1\0"[..]);
    let push_len_bytes = |dst: &mut Vec<u8>, bytes: &[u8]| {
        dst.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        dst.extend_from_slice(bytes);
    };
    push_len_bytes(&mut buf, mode_tag.as_bytes());
    push_len_bytes(&mut buf, std_fp.as_bytes());
    push_len_bytes(&mut buf, pkg_name.as_bytes());
    push_len_bytes(&mut buf, semver.to_string().as_bytes());

    let manifest_path = pkg_dir.join("trit.toml");
    if manifest_path.is_file() {
        let bytes = fs::read(&manifest_path)
            .map_err(|e| format!("failed to read '{}': {e}", manifest_path.display()))?;
        push_len_bytes(&mut buf, b"trit.toml");
        push_len_bytes(&mut buf, &bytes);
    }

    let mut files = Vec::new();
    collect_tril_files(&pkg_dir.join("src"), &mut files);
    let root_lib = pkg_dir.join("lib.tril");
    if root_lib.is_file() {
        files.push(root_lib);
    }
    for &extra in extra_files {
        if extra.is_file() && !files.iter().any(|f| f == extra) {
            files.push(extra.to_path_buf());
        }
    }

    let mut labeled: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|p| {
            let label = p
                .strip_prefix(pkg_dir)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            (label, p)
        })
        .collect();
    labeled.sort_by(|a, b| a.0.cmp(&b.0));
    labeled.dedup_by(|a, b| a.0 == b.0);

    for (label, path) in labeled {
        let bytes =
            fs::read(&path).map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
        push_len_bytes(&mut buf, label.as_bytes());
        push_len_bytes(&mut buf, &bytes);
    }

    let mut sorted_deps: Vec<(String, String)> = dep_fps.to_vec();
    sorted_deps.sort();
    sorted_deps.dedup();
    for (name, fp) in sorted_deps {
        push_len_bytes(&mut buf, name.as_bytes());
        push_len_bytes(&mut buf, fp.as_bytes());
    }

    Ok(sha256(&buf).to_hex())
}

pub fn check_target_fresh(cache_path: &Path, input_fp: &str) -> Option<TargetCacheRecord> {
    let text = fs::read_to_string(cache_path).ok()?;
    let rec: TargetCacheRecord = toml::from_str(&text).ok()?;
    if rec.version != 1 || rec.input_fp != input_fp {
        return None;
    }
    for out in &rec.outputs {
        let bytes = fs::read(&out.path).ok()?;
        if sha256(&bytes).to_hex() != out.sha256 {
            return None;
        }
    }
    Some(rec)
}

pub fn write_target_cache(cache_path: &Path, record: &TargetCacheRecord) -> Result<(), String> {
    let text = toml::to_string_pretty(record)
        .map_err(|e| format!("failed to serialize build cache: {e}"))?;
    write_atomic_bytes(cache_path, text.as_bytes())
}

pub fn load_cached_stored_dynas(refs: &[CachedDynaRef]) -> Option<Vec<StoredDyna>> {
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let path = PathBuf::from(&r.path);
        let bytes = fs::read(&path).ok()?;
        let image = verify_dyna_bytes(&bytes).ok()?;
        out.push(StoredDyna {
            store_key: r.store_key.clone(),
            meta: image.meta.clone(),
            path,
            image: Arc::new(image),
        });
    }
    Some(out)
}

pub fn cached_needs_from(needs: &[DynaNeed]) -> Vec<CachedNeed> {
    needs
        .iter()
        .map(|n| CachedNeed {
            name: n.name.clone(),
            version_req: n.version_req.clone(),
            sha256: (!n.preferred_hash.is_zero()).then(|| n.preferred_hash.to_hex()),
        })
        .collect()
}

pub fn dyna_needs_from_cached(needs: &[CachedNeed]) -> Vec<DynaNeed> {
    needs
        .iter()
        .map(|n| DynaNeed {
            name: n.name.clone(),
            version_req: n.version_req.clone(),
            preferred_hash: n
                .sha256
                .as_deref()
                .and_then(|s| ContentHash::from_hex(s).ok())
                .unwrap_or(ContentHash::ZERO),
        })
        .collect()
}
