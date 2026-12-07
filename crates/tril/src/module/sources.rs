//! Built-in and filesystem/memory `ModuleSource` implementations.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use super::ModuleSource;

pub struct EmptyModuleSource;

impl ModuleSource for EmptyModuleSource {
    fn has_module(&self, _path: &[String]) -> bool {
        false
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        Err(format!("module '{}' not found", path.join(".")))
    }
}

pub struct FsModuleSource {
    pub root_dir: PathBuf,
}

impl FsModuleSource {
    fn resolve_path(&self, path: &[String]) -> Result<PathBuf, String> {
        if path.is_empty() {
            return Err("empty module path".to_string());
        }
        let mut p = self.root_dir.clone();
        for (i, seg) in path.iter().enumerate() {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains(['/', '\\']) {
                return Err(format!("invalid module path segment '{seg}'"));
            }
            if i + 1 == path.len() {
                p.push(format!("{seg}.tril"));
            } else {
                p.push(seg);
            }
        }
        Ok(p)
    }
}

impl ModuleSource for FsModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.resolve_path(path).is_ok_and(|p| p.is_file())
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        let p = self.resolve_path(path)?;
        fs::read_to_string(&p).map_err(|e| format!("failed to read '{}': {e}", p.display()))
    }

    fn display_path(&self, path: &[String]) -> String {
        self.resolve_path(path).map_or_else(
            |_| format!("{}.tril", path.join("/")),
            |p| p.display().to_string(),
        )
    }
}

pub struct MemoryModuleSource {
    modules: HashMap<String, String>,
}

impl MemoryModuleSource {
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let mut modules = HashMap::new();
        for (name, src) in pairs {
            modules.insert((*name).to_string(), (*src).to_string());
        }
        Self { modules }
    }
}

impl ModuleSource for MemoryModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.modules.contains_key(&path.join("."))
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        let key = path.join(".");
        self.modules
            .get(&key)
            .cloned()
            .ok_or_else(|| format!("module '{key}' not found"))
    }
}
