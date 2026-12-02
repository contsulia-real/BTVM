pub(super) struct SymbolMap {
    func_labels: Vec<(i64, String)>,
    all_labels: Vec<(i64, String)>,
    source_lines: Vec<(i64, String, u32)>,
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
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (kind, rest) = line
                .split_once(char::is_whitespace)
                .ok_or_else(|| format!("invalid symbol map entry at line {}", idx + 1))?;
            let rest = rest.trim_start();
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
}
