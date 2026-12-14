//! Shared BTVM networking constants, control commands, poll entries, and address helpers.

use std::net::IpAddr;
use std::str::FromStr;

use crate::host::SysError;

pub const POLL_READ: i64 = 1;
pub const POLL_WRITE: i64 = 3;
pub const POLL_ERR: i64 = 9;

pub const NET_CTL_SHUTDOWN: i64 = 0;
pub const NET_CTL_SET_NONBLOCK: i64 = 1;
pub const NET_CTL_SET_READ_TIMEOUT: i64 = 2;
pub const NET_CTL_SET_WRITE_TIMEOUT: i64 = 3;
pub const NET_CTL_SET_NODELAY: i64 = 4;
pub const NET_CTL_LOCAL_ADDR: i64 = 5;
pub const NET_CTL_PEER_ADDR: i64 = 6;
pub const NET_CTL_TLS_UPGRADE: i64 = 7;
pub const NET_CTL_SET_BROADCAST: i64 = 8;
pub const NET_CTL_UDP_CONNECT: i64 = 9;

pub const QUIC_STREAM_BIDI: i64 = 0;
pub const QUIC_STREAM_UNI: i64 = 1;

pub const QUIC_CTL_CLOSE: i64 = 0;
pub const QUIC_CTL_LOCAL_ADDR: i64 = 1;
pub const QUIC_CTL_PEER_ADDR: i64 = 2;
pub const QUIC_CTL_ALPN: i64 = 3;
pub const QUIC_CTL_SET_NONBLOCK: i64 = 4;
pub const QUIC_CTL_SET_READ_TIMEOUT: i64 = 5;
pub const QUIC_CTL_SET_WRITE_TIMEOUT: i64 = 6;
pub const QUIC_CTL_MAX_DATAGRAM_SIZE: i64 = 7;

pub const MAX_NET_ADDR_BYTES: i64 = 1024;
pub const MAX_NET_HOST_BYTES: i64 = 1024;
pub const MAX_UDP_PACKET_BYTES: usize = 65_536;
pub const MAX_POLL_FDS: usize = 1024;
pub const MAX_QUIC_CERT_BYTES: i64 = 65_536;
pub const MAX_QUIC_ALPN_BYTES: i64 = 256;
pub const MAX_QUIC_DATAGRAM_BYTES: usize = 65_536;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetShutdown {
    Read,
    Write,
    Both,
}

impl NetShutdown {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            -1 => Ok(Self::Read),
            1 => Ok(Self::Write),
            0 => Ok(Self::Both),
            _ => Err(SysError::Einval),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetCtlResult {
    Unit,
    Addr(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuicCtlResult {
    Unit,
    Value(i64),
    Text(String),
}

/// Parses a comma-separated list of non-empty ASCII ALPN protocol identifiers.
pub fn parse_alpn_list(raw: &str) -> Result<Vec<Vec<u8>>, SysError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for token in raw.split(',') {
        if token.is_empty()
            || token.len() > 255
            || !token.is_ascii()
            || token.chars().any(|c| c.is_control())
        {
            return Err(SysError::Einval);
        }
        out.push(token.as_bytes().to_vec());
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PollEntry {
    pub fd: i64,
    pub events: i64,
    pub revents: i64,
}

/// Decodes a base-3 ternary poll bitmask (`3^0=read`, `3^1=write`, `3^2=err`).
pub fn decode_poll_mask(mut word: i64) -> Result<(bool, bool, bool), SysError> {
    if word < 0 {
        return Err(SysError::Einval);
    }
    let mut bits = [false; 3];
    for slot in &mut bits {
        let digit = word % 3;
        if digit > 1 {
            return Err(SysError::Einval);
        }
        *slot = digit == 1;
        word /= 3;
    }
    if word != 0 {
        return Err(SysError::Einval);
    }
    Ok((bits[0], bits[1], bits[2]))
}

/// Encodes `(readable, writable, err)` into a base-3 ternary poll bitmask.
pub const fn encode_poll_mask(readable: bool, writable: bool, err: bool) -> i64 {
    (if readable { POLL_READ } else { 0 })
        + (if writable { POLL_WRITE } else { 0 })
        + (if err { POLL_ERR } else { 0 })
}

/// Splits `"host:port"` or `"[ipv6]:port"` into `(unbracketed_lowercase_host, port)`.
pub fn split_host_port(addr: &str) -> Result<(String, u16), SysError> {
    if addr.is_empty()
        || addr
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(SysError::Einval);
    }
    let (host_part, port_part) = if addr.starts_with('[') {
        let end = addr.find(']').ok_or(SysError::Einval)?;
        let h = &addr[1..end];
        let rest = &addr[end + 1..];
        let p = rest.strip_prefix(':').ok_or(SysError::Einval)?;
        (h, p)
    } else {
        let (h, p) = addr.rsplit_once(':').ok_or(SysError::Einval)?;
        if h.contains(':') {
            return Err(SysError::Einval);
        }
        (h, p)
    };
    if host_part.is_empty()
        || host_part.contains('[')
        || host_part.contains(']')
        || host_part.contains('/')
        || host_part.contains('\\')
        || port_part.is_empty()
        || !port_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(SysError::Einval);
    }
    let port = port_part.parse::<u16>().map_err(|_| SysError::Einval)?;
    Ok((host_part.to_ascii_lowercase(), port))
}

/// Formats `(host, port)`, bracketing IPv6 addresses.
pub fn format_host_port(host: &str, port: u16) -> String {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if unbracketed.contains(':') {
        format!("[{unbracketed}]:{port}")
    } else {
        format!("{unbracketed}:{port}")
    }
}

/// Validates and canonicalizes an address string, returning `(host, port, canonical_target)`.
pub fn canonical_net_target(addr: &str) -> Result<(String, u16, String), SysError> {
    let (host, port) = split_host_port(addr)?;
    let canon = format_host_port(&host, port);
    Ok((host, port, canon))
}

/// Normalizes a hostname or IP string for DNS resolution and permission checks.
pub fn normalize_dns_host(host: &str) -> Result<String, SysError> {
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(SysError::Einval);
    }
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if unbracketed.is_empty()
        || unbracketed.contains('[')
        || unbracketed.contains(']')
        || unbracketed.contains('/')
        || unbracketed.contains('\\')
    {
        return Err(SysError::Einval);
    }
    Ok(unbracketed.to_ascii_lowercase())
}

/// Returns `true` when `host` parses directly as an IPv4 or IPv6 literal.
pub fn is_ip_literal(host: &str) -> bool {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    IpAddr::from_str(unbracketed).is_ok()
}
