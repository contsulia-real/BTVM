use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use super::{PermissionStore, PersistentGrant, PersistentGrantEntry};

/// Resolves the default persistent permission database path (`BTVM_PERM_STORE` or `~/.btvm/permissions.db`).
pub fn default_permission_store_path() -> Result<PathBuf, String> {
    if let Some(raw) = env::var_os("BTVM_PERM_STORE")
        && !raw.is_empty()
    {
        return Ok(PathBuf::from(raw));
    }
    if let Some(home) = env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()))
    {
        return Ok(PathBuf::from(home).join(".btvm").join("permissions.db"));
    }
    Err("cannot determine home directory for permission store (set BTVM_PERM_STORE)".into())
}

/// Plain-text, atomically updated persistent permission store (`~/.btvm/permissions.db`).
#[derive(Clone, Debug)]
pub struct FilePermissionStore {
    path: PathBuf,
}

impl FilePermissionStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn open_default() -> Result<Self, String> {
        Ok(Self::new(default_permission_store_path()?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_entries(&self) -> Result<Vec<PersistentGrantEntry>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(&self.path)
            .map_err(|e| format!("failed to read '{}': {e}", self.path.display()))?;
        let mut out = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 5 {
                return Err(format!(
                    "malformed permission record in '{}' at line {}",
                    self.path.display(),
                    idx + 1
                ));
            }
            let grant = match parts[4].trim() {
                "always" => PersistentGrant::Always,
                "while_in_use" => PersistentGrant::WhileInUse,
                other => {
                    return Err(format!(
                        "invalid grant '{other}' in '{}' at line {}",
                        self.path.display(),
                        idx + 1
                    ));
                }
            };
            out.push(PersistentGrantEntry {
                pkg_name: parts[0].to_string(),
                pkg_version: parts[1].to_string(),
                content_hash_hex: parts[2].to_string(),
                permission: parts[3].to_string(),
                grant,
            });
        }
        Ok(out)
    }

    fn save_entries(&self, entries: &[PersistentGrantEntry]) -> Result<(), String> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create '{}': {e}", parent.display()))?;
        }
        let mut content = String::from("# btvm permission store v1\n");
        for entry in entries {
            let grant_str = match entry.grant {
                PersistentGrant::Always => "always",
                PersistentGrant::WhileInUse => "while_in_use",
            };
            content.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                entry.pkg_name,
                entry.pkg_version,
                entry.content_hash_hex,
                entry.permission,
                grant_str
            ));
        }
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&tmp, content.as_bytes())
            .map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
        if self.path.exists() {
            let _ = fs::remove_file(&self.path);
        }
        if let Err(rename_err) = fs::rename(&tmp, &self.path) {
            if let Err(copy_err) = fs::copy(&tmp, &self.path) {
                let _ = fs::remove_file(&tmp);
                return Err(format!(
                    "failed to update '{}' (rename: {rename_err}; copy: {copy_err})",
                    self.path.display()
                ));
            }
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }
}

impl PermissionStore for FilePermissionStore {
    fn lookup(
        &self,
        pkg_name: &str,
        content_hash_hex: &str,
        canonical_perm: &str,
    ) -> Result<Option<PersistentGrant>, String> {
        let entries = self.load_entries()?;
        Ok(entries
            .into_iter()
            .find(|e| {
                e.pkg_name == pkg_name
                    && e.content_hash_hex == content_hash_hex
                    && e.permission == canonical_perm
            })
            .map(|e| e.grant))
    }

    fn record(&mut self, entry: PersistentGrantEntry) -> Result<(), String> {
        if entry.pkg_name.contains('\t')
            || entry.pkg_version.contains('\t')
            || entry.content_hash_hex.contains('\t')
            || entry.permission.contains('\t')
            || entry.permission.contains('\n')
            || entry.permission.contains('\r')
        {
            return Err("invalid control character in permission store entry".into());
        }
        let mut entries = self.load_entries()?;
        if let Some(existing) = entries.iter_mut().find(|e| {
            e.pkg_name == entry.pkg_name
                && e.content_hash_hex == entry.content_hash_hex
                && e.permission == entry.permission
        }) {
            *existing = entry;
        } else {
            entries.push(entry);
        }
        self.save_entries(&entries)
    }

    fn list(&self) -> Result<Vec<PersistentGrantEntry>, String> {
        self.load_entries()
    }

    fn revoke(&mut self, pkg_or_hash: &str, perm: Option<&str>) -> Result<usize, String> {
        let mut entries = self.load_entries()?;
        let before = entries.len();
        entries.retain(|e| {
            let target_matches =
                e.pkg_name == pkg_or_hash || e.content_hash_hex.starts_with(pkg_or_hash);
            let perm_matches = perm.is_none_or(|p| e.permission == p);
            !(target_matches && perm_matches)
        });
        let removed = before - entries.len();
        if removed > 0 {
            self.save_entries(&entries)?;
        }
        Ok(removed)
    }

    fn clear(&mut self) -> Result<usize, String> {
        let entries = self.load_entries()?;
        let count = entries.len();
        if count > 0 || self.path.exists() {
            self.save_entries(&[])?;
        }
        Ok(count)
    }
}
