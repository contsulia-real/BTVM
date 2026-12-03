//! `ModuleSource` backed by in-memory `.tlib` or `.dyna` interface stubs.

use std::collections::HashMap;

use btvm::dyna::{DynaImage, DynaStubKind};
use tasm::tlib::{StubKind, TlibArchive};

use crate::module::ModuleSource;

fn group_stub_entries<'a>(
    items: impl Iterator<Item = (&'a [String], bool, &'a str)>,
) -> HashMap<Vec<String>, String> {
    let mut grouped: HashMap<Vec<String>, (Vec<&'a str>, Vec<&'a str>)> = HashMap::new();
    for (path, is_header, content) in items {
        let entry = grouped.entry(path.to_vec()).or_default();
        if is_header {
            entry.0.push(content);
        } else {
            entry.1.push(content);
        }
    }
    let mut files = HashMap::with_capacity(grouped.len());
    for (path, (headers, generics)) in grouped {
        let mut merged = String::new();
        for chunk in headers.into_iter().chain(generics) {
            let trimmed = chunk.trim_end();
            if !trimmed.is_empty() {
                if !merged.is_empty() {
                    merged.push_str("\n\n");
                }
                merged.push_str(trimmed);
            }
        }
        if !merged.is_empty() {
            merged.push('\n');
        }
        files.insert(path, merged);
    }
    files
}

pub struct TlibModuleSource {
    pkg_name: String,
    files: HashMap<Vec<String>, String>,
}

impl TlibModuleSource {
    pub fn new(pkg_name: impl Into<String>, archive: &TlibArchive) -> Self {
        let files = group_stub_entries(archive.stubs.iter().map(|s| {
            (
                s.module_path.as_slice(),
                s.kind == StubKind::InterfaceHeader,
                s.content.as_str(),
            )
        }));
        Self {
            pkg_name: pkg_name.into(),
            files,
        }
    }
}

impl ModuleSource for TlibModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.files.contains_key(path)
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        self.files.get(path).cloned().ok_or_else(|| {
            format!(
                "module '{}' not found in .tlib '{}'",
                path.join("."),
                self.pkg_name
            )
        })
    }

    fn display_path(&self, path: &[String]) -> String {
        format!("<tlib:{}/{}.tril>", self.pkg_name, path.join("/"))
    }

    fn is_tlib_stub(&self) -> bool {
        true
    }
}

pub struct DynaModuleSource {
    pkg_name: String,
    meta: btvm::pkg_meta::PackageMeta,
    version_req: String,
    files: HashMap<Vec<String>, String>,
}

impl DynaModuleSource {
    pub fn new(
        pkg_name: impl Into<String>,
        _runtime_name: impl Into<String>,
        image: &DynaImage,
    ) -> Self {
        Self::with_version_req(pkg_name, None, image)
    }

    pub fn with_version_req(
        pkg_name: impl Into<String>,
        version_req_override: Option<String>,
        image: &DynaImage,
    ) -> Self {
        let files = group_stub_entries(image.stubs.iter().map(|s| {
            (
                s.module_path.as_slice(),
                s.kind == DynaStubKind::InterfaceHeader,
                s.content.as_str(),
            )
        }));
        let version_req =
            version_req_override.unwrap_or_else(|| format!("^{}", image.meta.version));
        Self {
            pkg_name: pkg_name.into(),
            meta: image.meta.clone(),
            version_req,
            files,
        }
    }
}

impl ModuleSource for DynaModuleSource {
    fn has_module(&self, path: &[String]) -> bool {
        self.files.contains_key(path)
    }

    fn read_module(&self, path: &[String]) -> Result<String, String> {
        self.files.get(path).cloned().ok_or_else(|| {
            format!(
                "module '{}' not found in .dyna '{}'",
                path.join("."),
                self.pkg_name
            )
        })
    }

    fn display_path(&self, path: &[String]) -> String {
        format!("<dyna:{}/{}.tril>", self.pkg_name, path.join("/"))
    }

    fn is_tlib_stub(&self) -> bool {
        true
    }

    fn dyna_dep_ref(&self) -> Option<crate::ast::DynaDepRef> {
        Some(crate::ast::DynaDepRef {
            name: self.meta.name.clone(),
            version_req: self.version_req.clone(),
            preferred_hash: self.meta.content_hash,
        })
    }
}
