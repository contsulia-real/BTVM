use std::collections::HashMap;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SymbolVar {
    pub(super) name: String,
    pub(super) fp_offset: i64,
    pub(super) width_trits: i64,
    pub(super) indirect: bool,
    pub(super) type_name: String,
}

pub(super) struct SymbolMap {
    func_labels: Vec<(i64, String)>,
    all_labels: Vec<(i64, String)>,
    source_lines: Vec<(i64, String, u32)>,
    vars: HashMap<String, Vec<SymbolVar>>,
}

impl SymbolMap {
    fn is_internal_label(name: &str) -> bool {
        name.starts_with("__L_")
            || name.starts_with("cmp_")
            || name.starts_with("fcmp_")
            || name.rsplit_once("_bb").is_some_and(|(prefix, suffix)| {
                !prefix.is_empty()
                    && !suffix.is_empty()
                    && suffix.chars().all(|c| c.is_ascii_digit())
            })
    }

    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let mut all_labels = Vec::new();
        let mut func_labels = Vec::new();
        let mut source_lines = Vec::new();
        let mut vars: HashMap<String, Vec<SymbolVar>> = HashMap::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (kind, rest) = line
                .split_once(char::is_whitespace)
                .ok_or_else(|| format!("invalid symbol map entry at line {}", idx + 1))?;
            let rest = rest.trim_start();
            if kind == "V" {
                let mut parts = rest.split_whitespace();
                let func_label = parts
                    .next()
                    .ok_or_else(|| format!("invalid variable record at line {}", idx + 1))?;
                let name = parts
                    .next()
                    .ok_or_else(|| format!("invalid variable record at line {}", idx + 1))?;
                let fp_offset: i64 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| format!("invalid fp_offset at line {}", idx + 1))?;
                let width_trits: i64 = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| format!("invalid width at line {}", idx + 1))?;
                let indirect = match parts.next() {
                    Some("0") => false,
                    Some("1") => true,
                    _ => return Err(format!("invalid indirect flag at line {}", idx + 1)),
                };
                let type_name = parts
                    .next()
                    .ok_or_else(|| format!("missing variable type at line {}", idx + 1))?;
                vars.entry(func_label.to_string())
                    .or_default()
                    .push(SymbolVar {
                        name: name.to_string(),
                        fp_offset,
                        width_trits,
                        indirect,
                        type_name: type_name.to_string(),
                    });
                continue;
            }
            let (pc_str, payload) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| format!("invalid symbol map entry at line {}", idx + 1))?;
            let pc: i64 = pc_str
                .parse()
                .map_err(|_| format!("invalid PC '{}' at line {}", pc_str, idx + 1))?;
            let payload = payload.trim();
            match kind {
                "L" => {
                    if payload.is_empty() {
                        return Err(format!("empty label at line {}", idx + 1));
                    }
                    if !Self::is_internal_label(payload) {
                        func_labels.push((pc, payload.to_string()));
                    }
                    all_labels.push((pc, payload.to_string()));
                }
                "S" => {
                    let (file, ln_str) = payload
                        .rsplit_once(':')
                        .ok_or_else(|| format!("invalid source location at line {}", idx + 1))?;
                    let ln: u32 = ln_str.parse().map_err(|_| {
                        format!("invalid line number '{}' at line {}", ln_str, idx + 1)
                    })?;
                    source_lines.push((pc, file.to_string(), ln));
                }
                _ => {
                    return Err(format!(
                        "unknown symbol map record '{}' at line {}",
                        kind,
                        idx + 1
                    ));
                }
            }
        }
        all_labels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        all_labels.dedup();
        func_labels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        func_labels.dedup();
        source_lines.sort_by_key(|a| a.0);
        source_lines.dedup_by_key(|(pc, _, _)| *pc);
        Ok(Self {
            func_labels,
            all_labels,
            source_lines,
            vars,
        })
    }

    pub(super) fn resolve_function(&self, pc: i64) -> Option<(&str, i64)> {
        let idx = self.func_labels.partition_point(|(addr, _)| *addr <= pc);
        if idx > 0 {
            let (addr, ref name) = self.func_labels[idx - 1];
            return Some((name.as_str(), pc - addr));
        }
        let idx = self.all_labels.partition_point(|(addr, _)| *addr <= pc);
        if idx > 0 {
            let (addr, ref name) = self.all_labels[idx - 1];
            return Some((name.as_str(), pc - addr));
        }
        None
    }

    pub(super) fn resolve_source(&self, pc: i64) -> Option<(&str, u32)> {
        let idx = self
            .source_lines
            .partition_point(|(addr, _, _)| *addr <= pc);
        if idx == 0 {
            return None;
        }
        let (s_pc, ref file, line) = self.source_lines[idx - 1];
        if let Some((_, off)) = self.resolve_function(pc) {
            let fn_start = pc - off;
            if s_pc < fn_start {
                return None;
            }
        }
        Some((file.as_str(), line))
    }

    pub(super) fn format_location(&self, pc: i64) -> Option<String> {
        let func = self.resolve_function(pc);
        let src = self.resolve_source(pc);
        match (func, src) {
            (Some((name, 0)), Some((file, line))) => Some(format!("{name} @ {file}:{line}")),
            (Some((name, off)), Some((file, line))) => {
                Some(format!("{name}+{off} @ {file}:{line}"))
            }
            (Some((name, 0)), None) => Some(name.to_string()),
            (Some((name, off)), None) => Some(format!("{name}+{off}")),
            (None, Some((file, line))) => Some(format!("{file}:{line}")),
            (None, None) => None,
        }
    }

    pub(super) fn has_source_lines(&self) -> bool {
        !self.source_lines.is_empty()
    }

    pub(super) fn vars_for_func(&self, func_label: &str) -> &[SymbolVar] {
        self.vars.get(func_label).map_or(&[], Vec::as_slice)
    }

    pub(super) fn resolve_label_pc(&self, query: &str) -> Option<(i64, String)> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if let Some((pc, name)) = self.all_labels.iter().find(|(_, n)| n == q) {
            return Some((*pc, name.clone()));
        }
        let fn_prefixed = format!("__fn_{q}");
        if let Some((pc, name)) = self.func_labels.iter().find(|(_, n)| n == &fn_prefixed) {
            return Some((*pc, name.clone()));
        }
        let mut suffix_matches = self.func_labels.iter().filter(|(_, name)| {
            name.ends_with(&format!("::{q}")) || name.ends_with(&format!("__{q}"))
        });
        if let Some(first) = suffix_matches.next()
            && suffix_matches.next().is_none()
        {
            return Some((first.0, first.1.clone()));
        }
        None
    }

    pub(super) fn resolve_source_pc(
        &self,
        file_query: &str,
        line: u32,
    ) -> Option<(i64, String, u32)> {
        let fq = file_query.trim().replace('\\', "/");
        if fq.is_empty() {
            return None;
        }
        let matches_file = |f: &str| -> bool {
            let norm = f.replace('\\', "/");
            norm == fq || norm.ends_with(&format!("/{fq}")) || f == file_query.trim()
        };
        if let Some((pc, f, ln)) = self
            .source_lines
            .iter()
            .find(|(_, f, ln)| *ln == line && matches_file(f))
        {
            return Some((*pc, f.clone(), *ln));
        }
        self.source_lines
            .iter()
            .filter(|(_, f, ln)| *ln >= line && matches_file(f))
            .min_by_key(|(pc, _, ln)| (*ln, *pc))
            .map(|(pc, f, ln)| (*pc, f.clone(), *ln))
    }
}
