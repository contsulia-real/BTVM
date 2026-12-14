//! Permission manifest rules, program identity hashing, persistent stores, and 4-level JIT elevation.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use crate::host::SysError;
use crate::pkg_meta::{ContentHash, PackageMeta};
use crate::tef::TefProgram;

mod rule;
#[cfg(feature = "std-host")]
pub mod store;
#[cfg(test)]
mod tests;

use rule::PermissionRule;

/// Objective capability categories covered by BTVM permission manifests and JIT elevation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PermissionKind {
    NetConnect,
    NetListen,
    NetDns,
    FsRead,
    FsRw,
    GuiWindow,
    GuiClipboardRead,
    GuiClipboardWrite,
    GuiFullscreen,
}

impl PermissionKind {
    /// Returns the canonical permission key used in persistent stores and session caches.
    pub fn canonical_key(self, target: &str) -> String {
        match self {
            Self::NetConnect => format!("net:connect:{target}"),
            Self::NetListen => format!("net:listen:{target}"),
            Self::NetDns => format!("net:dns:{target}"),
            Self::FsRead => format!("fs:read:{target}"),
            Self::FsRw => format!("fs:rw:{target}"),
            Self::GuiWindow => "gui:window".to_string(),
            Self::GuiClipboardRead => "gui:clipboard:read".to_string(),
            Self::GuiClipboardWrite => "gui:clipboard:write".to_string(),
            Self::GuiFullscreen => "gui:fullscreen".to_string(),
        }
    }

    /// Returns the objective human-readable scope string shown in elevation prompts.
    pub fn display_scope(self, target: &str) -> String {
        match self {
            Self::NetConnect => format!("net:connect {target}"),
            Self::NetListen => format!("net:listen {target}"),
            Self::NetDns => format!("net:dns {target}"),
            Self::FsRead => format!("fs:read {target}"),
            Self::FsRw => format!("fs:rw {target}"),
            Self::GuiWindow => "gui:window".to_string(),
            Self::GuiClipboardRead => "gui:clipboard:read".to_string(),
            Self::GuiClipboardWrite => "gui:clipboard:write".to_string(),
            Self::GuiFullscreen => "gui:fullscreen".to_string(),
        }
    }
}

/// Exact four-level authorization decision returned by host elevation prompts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermissionGrant {
    Always,
    WhileInUse,
    Once,
    Deny,
}

/// Strictly objective permission elevation request (contains NO developer-supplied prose/reasons).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PermissionRequest<'a> {
    pub pkg_name: Option<&'a str>,
    pub pkg_version: Option<&'a str>,
    pub content_hash_short: Option<&'a str>,
    pub content_hash_hex: Option<&'a str>,
    pub kind: PermissionKind,
    pub target: &'a str,
}

impl PermissionRequest<'_> {
    pub fn canonical_key(&self) -> String {
        self.kind.canonical_key(self.target)
    }

    pub fn display_scope(&self) -> String {
        self.kind.display_scope(self.target)
    }

    /// Formats the fixed objective CLI prompt without any developer-provided justification text.
    pub fn format_objective_prompt(&self) -> String {
        let identity = match (self.pkg_name, self.pkg_version, self.content_hash_short) {
            (Some(name), Some(ver), Some(hash)) => format!("{name} ({ver}, sha256:{hash})"),
            (Some(name), Some(ver), None) => format!("{name} ({ver})"),
            (Some(name), None, Some(hash)) => format!("{name} (sha256:{hash})"),
            (Some(name), None, None) => name.to_string(),
            (None, _, _) => "<anonymous>".to_string(),
        };
        format!(
            "[btvm] 程序 {identity} 请求权限：\n  权限：{}\n选择操作：[1] 一直允许  [2] 使用时允许  [3] 本次允许  [4] 不允许 (默认): ",
            self.display_scope()
        )
    }
}

/// Validated, canonically sorted permission manifest embedded in `.tef` / `trit.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PermissionManifest {
    rules: Vec<String>,
}

impl PermissionManifest {
    /// Parses, validates, canonicalizes, sorts, and deduplicates a list of permission rules.
    pub fn new(raw_rules: Vec<String>) -> Result<Self, String> {
        let mut canonical = Vec::with_capacity(raw_rules.len());
        for raw in raw_rules {
            let parsed = PermissionRule::parse(&raw)?;
            canonical.push(parsed.canonical());
        }
        canonical.sort();
        canonical.dedup();
        Ok(Self { rules: canonical })
    }

    /// Validates rules already in `self` (e.g., before serialization).
    pub fn validate(&self) -> Result<(), String> {
        for rule in &self.rules {
            PermissionRule::parse(rule)?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn rules(&self) -> &[String] {
        &self.rules
    }

    pub fn has_gui(&self) -> bool {
        self.rules.iter().any(|r| r.starts_with("gui:"))
    }

    /// Checks whether a requested `(kind, target)` falls within this manifest's declared bounds.
    pub fn allows(&self, kind: PermissionKind, target: &str) -> bool {
        self.rules.iter().any(|raw| {
            PermissionRule::parse(raw)
                .map(|rule| rule.matches(kind, target))
                .unwrap_or(false)
        })
    }
}

/// Verified identity and declared permission manifest of a loaded `.tef` program.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramIdentity {
    pub meta: Option<PackageMeta>,
    pub actual_hash: ContentHash,
    pub hash_verified: bool,
    pub permissions: PermissionManifest,
}

impl ProgramIdentity {
    /// Extracts program identity and computes/verifies its SHA-256 content hash.
    pub fn from_program(program: &TefProgram) -> Self {
        let meta = program.meta.clone();
        let permissions = program.permissions.clone();
        if let Some(ref pkg_meta) = meta {
            let actual_hash = program.compute_content_hash().unwrap_or(ContentHash::ZERO);
            let hash_verified = if actual_hash.is_zero() {
                false
            } else if pkg_meta.content_hash.is_zero() {
                true
            } else {
                actual_hash == pkg_meta.content_hash
            };
            Self {
                meta,
                actual_hash,
                hash_verified,
                permissions,
            }
        } else {
            Self {
                meta: None,
                actual_hash: ContentHash::ZERO,
                hash_verified: false,
                permissions,
            }
        }
    }

    /// Returns `(pkg_name, pkg_version, hash_hex, hash_short)` when persistent storage is permitted.
    pub fn persistent_identity(&self) -> Option<(&str, String, String)> {
        if !self.hash_verified || self.actual_hash.is_zero() {
            return None;
        }
        let meta = self.meta.as_ref()?;
        Some((
            meta.name.as_str(),
            meta.version.to_string(),
            self.actual_hash.to_hex(),
        ))
    }
}

/// Persistent grant kinds saved across VM runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PersistentGrant {
    Always,
    WhileInUse,
}

impl fmt::Display for PersistentGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Always => f.write_str("Always"),
            Self::WhileInUse => f.write_str("WhileInUse"),
        }
    }
}

/// Single persisted authorization record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistentGrantEntry {
    pub pkg_name: String,
    pub pkg_version: String,
    pub content_hash_hex: String,
    pub permission: String,
    pub grant: PersistentGrant,
}

/// Abstraction over persistent local permission storage (`MemoryPermissionStore` or `FilePermissionStore`).
pub trait PermissionStore {
    fn lookup(
        &self,
        pkg_name: &str,
        content_hash_hex: &str,
        canonical_perm: &str,
    ) -> Result<Option<PersistentGrant>, String>;

    fn record(&mut self, entry: PersistentGrantEntry) -> Result<(), String>;

    fn list(&self) -> Result<Vec<PersistentGrantEntry>, String>;

    fn revoke(&mut self, pkg_or_hash: &str, perm: Option<&str>) -> Result<usize, String>;

    fn clear(&mut self) -> Result<usize, String>;
}

/// Zero-dependency in-memory permission store for `MemoryHost` and deterministic tests.
#[derive(Clone, Debug, Default)]
pub struct MemoryPermissionStore {
    entries: BTreeMap<(String, String, String), PersistentGrantEntry>,
}

impl MemoryPermissionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PermissionStore for MemoryPermissionStore {
    fn lookup(
        &self,
        pkg_name: &str,
        content_hash_hex: &str,
        canonical_perm: &str,
    ) -> Result<Option<PersistentGrant>, String> {
        Ok(self
            .entries
            .get(&(
                pkg_name.to_string(),
                content_hash_hex.to_string(),
                canonical_perm.to_string(),
            ))
            .map(|e| e.grant))
    }

    fn record(&mut self, entry: PersistentGrantEntry) -> Result<(), String> {
        let key = (
            entry.pkg_name.clone(),
            entry.content_hash_hex.clone(),
            entry.permission.clone(),
        );
        self.entries.insert(key, entry);
        Ok(())
    }

    fn list(&self) -> Result<Vec<PersistentGrantEntry>, String> {
        Ok(self.entries.values().cloned().collect())
    }

    fn revoke(&mut self, pkg_or_hash: &str, perm: Option<&str>) -> Result<usize, String> {
        let before = self.entries.len();
        self.entries.retain(|_, e| {
            let target_matches =
                e.pkg_name == pkg_or_hash || e.content_hash_hex.starts_with(pkg_or_hash);
            let perm_matches = perm.is_none_or(|p| e.permission == p);
            !(target_matches && perm_matches)
        });
        Ok(before - self.entries.len())
    }

    fn clear(&mut self) -> Result<usize, String> {
        let count = self.entries.len();
        self.entries.clear();
        Ok(count)
    }
}

/// Three-stage runtime permission adjudicator shared by `MemoryHost` and `StdHost`.
#[derive(Clone, Debug, Default)]
pub struct PermissionEnforcer {
    pub identity: Option<ProgramIdentity>,
    pub sandbox_only: bool,
    pub interactive: bool,
    session_grants: HashMap<String, PermissionGrant>,
}

impl PermissionEnforcer {
    pub fn new(sandbox_only: bool, interactive: bool) -> Self {
        Self {
            identity: None,
            sandbox_only,
            interactive,
            session_grants: HashMap::new(),
        }
    }

    pub fn set_identity(&mut self, identity: Option<ProgramIdentity>) {
        self.identity = identity;
        self.session_grants.clear();
    }

    /// Checks Stages 1-2 without prompting: returns `Ok(true)` only when interactive UI prompt is required.
    pub fn needs_interactive_prompt<S: PermissionStore + ?Sized>(
        &self,
        kind: PermissionKind,
        target: &str,
        store: Option<&S>,
    ) -> Result<bool, SysError> {
        if self.sandbox_only {
            return Err(SysError::Eacces);
        }
        let Some(identity) = self.identity.as_ref() else {
            return Err(SysError::Eacces);
        };
        if !identity.permissions.allows(kind, target) {
            return Err(SysError::Eacces);
        }
        let canonical_key = kind.canonical_key(target);
        if let Some(grant) = self.session_grants.get(&canonical_key).copied() {
            return match grant {
                PermissionGrant::Always | PermissionGrant::Once | PermissionGrant::WhileInUse => {
                    Ok(false)
                }
                PermissionGrant::Deny => Err(SysError::Eacces),
            };
        }
        if let (Some(store_ref), Some((pkg_name, _, hash_hex))) =
            (store, identity.persistent_identity())
            && let Ok(Some(_)) = store_ref.lookup(pkg_name, &hash_hex, &canonical_key)
        {
            return Ok(false);
        }
        if !self.interactive {
            return Err(SysError::Eacces);
        }
        Ok(true)
    }

    pub fn with_request<F, R>(&self, kind: PermissionKind, target: &str, f: F) -> Option<R>
    where
        F: FnOnce(&PermissionRequest<'_>) -> R,
    {
        let identity = self.identity.as_ref()?;
        let pkg_name = identity.meta.as_ref().map(|m| m.name.as_str());
        let pkg_version = identity.meta.as_ref().map(|m| m.version.to_string());
        let hash_hex = (!identity.actual_hash.is_zero()).then(|| identity.actual_hash.to_hex());
        let hash_short =
            (!identity.actual_hash.is_zero()).then(|| identity.actual_hash.short_hex());
        let req = PermissionRequest {
            pkg_name,
            pkg_version: pkg_version.as_deref(),
            content_hash_short: hash_short.as_deref(),
            content_hash_hex: hash_hex.as_deref(),
            kind,
            target,
        };
        Some(f(&req))
    }

    pub fn apply_decision<S: PermissionStore + ?Sized>(
        &mut self,
        kind: PermissionKind,
        target: &str,
        decision: PermissionGrant,
        in_use: bool,
        store: Option<&mut S>,
    ) -> Result<(), SysError> {
        let Some(identity) = self.identity.as_ref() else {
            return Err(SysError::Eacces);
        };
        if !identity.permissions.allows(kind, target) {
            return Err(SysError::Eacces);
        }
        let canonical_key = kind.canonical_key(target);
        match decision {
            PermissionGrant::Always => {
                self.session_grants
                    .insert(canonical_key.clone(), PermissionGrant::Always);
                if let (Some(store_mut), Some((name, ver, hex))) =
                    (store, identity.persistent_identity())
                {
                    let _ = store_mut.record(PersistentGrantEntry {
                        pkg_name: name.to_string(),
                        pkg_version: ver,
                        content_hash_hex: hex,
                        permission: canonical_key,
                        grant: PersistentGrant::Always,
                    });
                }
                Ok(())
            }
            PermissionGrant::WhileInUse => {
                self.session_grants
                    .insert(canonical_key.clone(), PermissionGrant::WhileInUse);
                if let (Some(store_mut), Some((name, ver, hex))) =
                    (store, identity.persistent_identity())
                {
                    let _ = store_mut.record(PersistentGrantEntry {
                        pkg_name: name.to_string(),
                        pkg_version: ver,
                        content_hash_hex: hex,
                        permission: canonical_key,
                        grant: PersistentGrant::WhileInUse,
                    });
                }
                if in_use {
                    Ok(())
                } else {
                    Err(SysError::Eacces)
                }
            }
            PermissionGrant::Once => {
                self.session_grants
                    .insert(canonical_key, PermissionGrant::Once);
                Ok(())
            }
            PermissionGrant::Deny => Err(SysError::Eacces),
        }
    }

    /// Executes the 3-stage adjudication flow for `(kind, target)`.
    pub fn authorize<S, P>(
        &mut self,
        kind: PermissionKind,
        target: &str,
        in_use: bool,
        store: Option<&mut S>,
        prompt: P,
    ) -> Result<(), SysError>
    where
        S: PermissionStore + ?Sized,
        P: FnOnce(&PermissionRequest<'_>) -> PermissionGrant,
    {
        if self.sandbox_only {
            return Err(SysError::Eacces);
        }
        let Some(identity) = self.identity.as_ref() else {
            return Err(SysError::Eacces);
        };

        // Stage 1: Manifest boundary check (undeclared or out-of-scope => immediate EACCES, zero prompt).
        if !identity.permissions.allows(kind, target) {
            return Err(SysError::Eacces);
        }

        let canonical_key = kind.canonical_key(target);

        // Stage 2a: Session cache check.
        if let Some(grant) = self.session_grants.get(&canonical_key).copied() {
            return match grant {
                PermissionGrant::Always | PermissionGrant::Once => Ok(()),
                PermissionGrant::WhileInUse => {
                    if in_use {
                        Ok(())
                    } else {
                        Err(SysError::Eacces)
                    }
                }
                PermissionGrant::Deny => Err(SysError::Eacces),
            };
        }

        // Stage 2b: Persistent store lookup (requires verified non-zero PackageMeta content hash).
        if let (Some(store_ref), Some((pkg_name, _, hash_hex))) =
            (store.as_deref(), identity.persistent_identity())
            && let Ok(Some(persisted)) = store_ref.lookup(pkg_name, &hash_hex, &canonical_key)
        {
            let mapped = match persisted {
                PersistentGrant::Always => PermissionGrant::Always,
                PersistentGrant::WhileInUse => PermissionGrant::WhileInUse,
            };
            self.session_grants.insert(canonical_key, mapped);
            return match persisted {
                PersistentGrant::Always => Ok(()),
                PersistentGrant::WhileInUse => {
                    if in_use {
                        Ok(())
                    } else {
                        Err(SysError::Eacces)
                    }
                }
            };
        }

        // Stage 3: Just-in-time elevation prompt.
        if !self.interactive {
            return Err(SysError::Eacces);
        }

        let Some(decision) = self.with_request(kind, target, prompt) else {
            return Err(SysError::Eacces);
        };
        self.apply_decision(kind, target, decision, in_use, store)
    }
}
