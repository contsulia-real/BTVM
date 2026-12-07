use crate::host::normalized_key;

use super::PermissionKind;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum HostSpec {
    Any,
    Exact(String),
}

impl HostSpec {
    fn parse(raw: &str, allow_any: bool) -> Result<Self, String> {
        if raw.is_empty()
            || raw
                .chars()
                .any(|c| c.is_control() || c.is_ascii_whitespace())
        {
            return Err(format!("invalid host specification '{raw}'"));
        }
        if raw == "*" {
            if allow_any {
                return Ok(Self::Any);
            }
            return Err("wildcard '*' is not allowed here".into());
        }
        if raw.contains('/') || raw.contains('\\') {
            return Err(format!("invalid host specification '{raw}'"));
        }
        let unbracketed = raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw);
        if unbracketed.is_empty() || unbracketed.contains('[') || unbracketed.contains(']') {
            return Err(format!("invalid host specification '{raw}'"));
        }
        Ok(Self::Exact(unbracketed.to_ascii_lowercase()))
    }

    fn matches(&self, target_host: &str) -> bool {
        let norm = normalize_host_for_match(target_host);
        if norm.is_empty() {
            return false;
        }
        match self {
            Self::Any => true,
            Self::Exact(expected) => expected == &norm,
        }
    }

    fn format_for_host_port(&self) -> String {
        match self {
            Self::Any => "*".to_string(),
            Self::Exact(h) if h.contains(':') => format!("[{h}]"),
            Self::Exact(h) => h.clone(),
        }
    }

    fn format_plain(&self) -> &str {
        match self {
            Self::Any => "*",
            Self::Exact(h) => h.as_str(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PortSpec {
    Any,
    Exact(u16),
    Range(u16, u16),
}

impl PortSpec {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw == "*" {
            return Ok(Self::Any);
        }
        if let Some((start_s, end_s)) = raw.split_once('-') {
            if start_s.is_empty()
                || end_s.is_empty()
                || !start_s.bytes().all(|b| b.is_ascii_digit())
                || !end_s.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(format!("invalid port range '{raw}'"));
            }
            let start: u16 = start_s
                .parse()
                .map_err(|_| format!("invalid port number '{start_s}'"))?;
            let end: u16 = end_s
                .parse()
                .map_err(|_| format!("invalid port number '{end_s}'"))?;
            if start > end {
                return Err(format!("port range '{raw}' has start > end"));
            }
            return Ok(Self::Range(start, end));
        }
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid port '{raw}'"));
        }
        let port: u16 = raw
            .parse()
            .map_err(|_| format!("invalid port '{raw}' (expected 0..=65535)"))?;
        Ok(Self::Exact(port))
    }

    fn matches(self, port: u16) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(p) => p == port,
            Self::Range(start, end) => (start..=end).contains(&port),
        }
    }

    fn canonical(self) -> String {
        match self {
            Self::Any => "*".to_string(),
            Self::Exact(p) => p.to_string(),
            Self::Range(a, b) => format!("{a}-{b}"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PermissionRule {
    NetLocal,
    NetAll,
    NetConnect { host: HostSpec, port: PortSpec },
    NetListen { host: HostSpec, port: PortSpec },
    NetDns { host: HostSpec },
    FsRead { path: String },
    FsRw { path: String },
    GuiWindow,
    GuiClipboardRead,
    GuiClipboardWrite,
    GuiFullscreen,
}

impl PermissionRule {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.chars().any(char::is_control) {
            return Err(format!("invalid permission rule '{raw}'"));
        }
        if let Some(rest) = raw.strip_prefix("net:") {
            if rest.chars().any(|c| c.is_ascii_whitespace()) {
                return Err(format!("whitespace is not allowed in net rule '{raw}'"));
            }
            return match rest {
                "local" => Ok(Self::NetLocal),
                "all" => Ok(Self::NetAll),
                _ => {
                    if let Some(addr) = rest.strip_prefix("connect:") {
                        let (host, port) = parse_host_port_spec(addr)?;
                        Ok(Self::NetConnect { host, port })
                    } else if let Some(addr) = rest.strip_prefix("listen:") {
                        let (host, port) = parse_host_port_spec(addr)?;
                        Ok(Self::NetListen { host, port })
                    } else if let Some(host_s) = rest.strip_prefix("dns:") {
                        let host = HostSpec::parse(host_s, true)?;
                        Ok(Self::NetDns { host })
                    } else {
                        Err(format!("unknown network permission rule '{raw}'"))
                    }
                }
            };
        }
        if let Some(rest) = raw.strip_prefix("fs:") {
            if let Some(rel) = rest.strip_prefix("read:") {
                let path = normalized_key(rel)
                    .map_err(|_| format!("invalid fs:read relative path '{rel}'"))?;
                return Ok(Self::FsRead { path });
            }
            if let Some(rel) = rest.strip_prefix("rw:") {
                let path = normalized_key(rel)
                    .map_err(|_| format!("invalid fs:rw relative path '{rel}'"))?;
                return Ok(Self::FsRw { path });
            }
            return Err(format!("unknown filesystem permission rule '{raw}'"));
        }
        if let Some(rest) = raw.strip_prefix("gui:") {
            return match rest {
                "window" => Ok(Self::GuiWindow),
                "clipboard:read" => Ok(Self::GuiClipboardRead),
                "clipboard:write" => Ok(Self::GuiClipboardWrite),
                "fullscreen" => Ok(Self::GuiFullscreen),
                _ => Err(format!("unknown gui permission rule '{raw}'")),
            };
        }
        Err(format!(
            "unknown permission rule '{raw}' (expected net:*, fs:*, or gui:*)"
        ))
    }

    pub(crate) fn canonical(&self) -> String {
        match self {
            Self::NetLocal => "net:local".to_string(),
            Self::NetAll => "net:all".to_string(),
            Self::NetConnect { host, port } => {
                format!(
                    "net:connect:{}:{}",
                    host.format_for_host_port(),
                    port.canonical()
                )
            }
            Self::NetListen { host, port } => {
                format!(
                    "net:listen:{}:{}",
                    host.format_for_host_port(),
                    port.canonical()
                )
            }
            Self::NetDns { host } => format!("net:dns:{}", host.format_plain()),
            Self::FsRead { path } => format!("fs:read:{path}"),
            Self::FsRw { path } => format!("fs:rw:{path}"),
            Self::GuiWindow => "gui:window".to_string(),
            Self::GuiClipboardRead => "gui:clipboard:read".to_string(),
            Self::GuiClipboardWrite => "gui:clipboard:write".to_string(),
            Self::GuiFullscreen => "gui:fullscreen".to_string(),
        }
    }

    pub(crate) fn matches(&self, kind: PermissionKind, target: &str) -> bool {
        match (self, kind) {
            (Self::NetAll, PermissionKind::NetConnect) => split_target_host_port(target).is_some(),
            (Self::NetAll, PermissionKind::NetListen) => split_target_host_port(target).is_some(),
            (Self::NetAll, PermissionKind::NetDns) => !normalize_host_for_match(target).is_empty(),
            (Self::NetLocal, PermissionKind::NetConnect | PermissionKind::NetListen) => {
                split_target_host_port(target)
                    .is_some_and(|(host, _)| is_local_host(&normalize_host_for_match(host)))
            }
            (Self::NetLocal, PermissionKind::NetDns) => {
                is_local_host(&normalize_host_for_match(target))
            }
            (Self::NetConnect { host, port }, PermissionKind::NetConnect) => {
                split_target_host_port(target)
                    .is_some_and(|(h, p)| host.matches(h) && port.matches(p))
            }
            (Self::NetConnect { host, .. }, PermissionKind::NetDns) => host.matches(target),
            (Self::NetListen { host, port }, PermissionKind::NetListen) => {
                split_target_host_port(target)
                    .is_some_and(|(h, p)| host.matches(h) && port.matches(p))
            }
            (Self::NetDns { host }, PermissionKind::NetDns) => host.matches(target),
            (Self::FsRead { path }, PermissionKind::FsRead) => fs_path_matches(path, target),
            (Self::FsRw { path }, PermissionKind::FsRead | PermissionKind::FsRw) => {
                fs_path_matches(path, target)
            }
            (Self::GuiWindow, PermissionKind::GuiWindow)
            | (Self::GuiClipboardRead, PermissionKind::GuiClipboardRead)
            | (Self::GuiClipboardWrite, PermissionKind::GuiClipboardWrite)
            | (Self::GuiFullscreen, PermissionKind::GuiFullscreen) => true,
            _ => false,
        }
    }
}

fn parse_host_port_spec(addr: &str) -> Result<(HostSpec, PortSpec), String> {
    let (host_raw, port_raw) = if addr.starts_with('[') {
        let end_bracket = addr
            .find(']')
            .ok_or_else(|| format!("unclosed '[' in address '{addr}'"))?;
        let host_part = &addr[..=end_bracket];
        let rest = &addr[end_bracket + 1..];
        let port_part = rest
            .strip_prefix(':')
            .ok_or_else(|| format!("missing ':port' in address '{addr}'"))?;
        (host_part, port_part)
    } else {
        let (h, p) = addr
            .rsplit_once(':')
            .ok_or_else(|| format!("missing ':port' in address '{addr}'"))?;
        if h.contains(':') {
            return Err(format!("IPv6 address in '{addr}' must be bracketed [...]"));
        }
        (h, p)
    };
    let host = HostSpec::parse(host_raw, true)?;
    let port = PortSpec::parse(port_raw)?;
    Ok((host, port))
}

fn split_target_host_port(target: &str) -> Option<(&str, u16)> {
    if target.is_empty()
        || target
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return None;
    }
    let (host, port_s) = if target.starts_with('[') {
        let end_bracket = target.find(']')?;
        let host_part = &target[1..end_bracket];
        let rest = &target[end_bracket + 1..];
        let port_part = rest.strip_prefix(':')?;
        (host_part, port_part)
    } else {
        let (h, p) = target.rsplit_once(':')?;
        if h.contains(':') {
            return None;
        }
        (h, p)
    };
    if host.is_empty() || port_s.is_empty() || !port_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port_s.parse::<u16>().ok()?;
    Some((host, port))
}

fn normalize_host_for_match(raw: &str) -> String {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return String::new();
    }
    let unbracketed = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    if unbracketed.is_empty()
        || unbracketed.contains('[')
        || unbracketed.contains(']')
        || unbracketed.contains('/')
        || unbracketed.contains('\\')
    {
        return String::new();
    }
    unbracketed.to_ascii_lowercase()
}

fn is_local_host(norm_host: &str) -> bool {
    matches!(norm_host, "127.0.0.1" | "::1" | "localhost")
}

fn fs_path_matches(rule_norm: &str, target: &str) -> bool {
    let Ok(target_norm) = normalized_key(target) else {
        return false;
    };
    if target_norm == rule_norm {
        return true;
    }
    target_norm
        .strip_prefix(rule_norm)
        .is_some_and(|rest| rest.starts_with('/'))
}
