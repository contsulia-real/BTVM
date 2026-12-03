//! Package identity metadata, strict SemVer parsing/matching, zero-dep SHA-256 content
//! hashing, and dynamic import descriptors shared across `.tef`, `.tlib`, and `.dyna`.

use std::fmt;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    pub const ZERO_ONE_ZERO: Self = Self {
        major: 0,
        minor: 1,
        patch: 0,
    };

    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let mut parts = trimmed.split('.');
        let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!(
                "invalid SemVer '{raw}': expected MAJOR.MINOR.PATCH"
            ));
        };
        let parse_comp = |part: &str| -> Result<u32, String> {
            if part.is_empty()
                || !part.bytes().all(|ch| ch.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return Err(format!("invalid SemVer component '{part}' in '{raw}'"));
            }
            part.parse::<u32>()
                .map_err(|e| format!("SemVer component out of range in '{raw}': {e}"))
        };
        Ok(Self {
            major: parse_comp(a)?,
            minor: parse_comp(b)?,
            patch: parse_comp(c)?,
        })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReqOp {
    Exact,
    Caret,
    Tilde,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReqClause {
    op: ReqOp,
    ver: SemVer,
}

impl ReqClause {
    fn matches(self, v: SemVer) -> bool {
        match self.op {
            ReqOp::Exact => v == self.ver,
            ReqOp::Gt => v > self.ver,
            ReqOp::Ge => v >= self.ver,
            ReqOp::Lt => v < self.ver,
            ReqOp::Le => v <= self.ver,
            ReqOp::Caret => {
                if v < self.ver {
                    return false;
                }
                let upper = if self.ver.major > 0 {
                    SemVer::new(self.ver.major.saturating_add(1), 0, 0)
                } else if self.ver.minor > 0 {
                    SemVer::new(0, self.ver.minor.saturating_add(1), 0)
                } else {
                    SemVer::new(0, 0, self.ver.patch.saturating_add(1))
                };
                v < upper
            }
            ReqOp::Tilde => {
                v >= self.ver
                    && v < SemVer::new(self.ver.major, self.ver.minor.saturating_add(1), 0)
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionReq {
    raw: String,
    clauses: Vec<ReqClause>,
}

impl VersionReq {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty SemVer requirement".into());
        }
        if trimmed == "*" {
            return Ok(Self {
                raw: "*".to_string(),
                clauses: Vec::new(),
            });
        }
        let mut clauses = Vec::new();
        for part in trimmed.split(',') {
            let clause = part.trim();
            if clause.is_empty() {
                return Err(format!("empty clause in SemVer requirement '{raw}'"));
            }
            if clause == "*" {
                continue;
            }
            let (op, rest) = if let Some(r) = clause.strip_prefix(">=") {
                (ReqOp::Ge, r)
            } else if let Some(r) = clause.strip_prefix("<=") {
                (ReqOp::Le, r)
            } else if let Some(r) = clause.strip_prefix('>') {
                (ReqOp::Gt, r)
            } else if let Some(r) = clause.strip_prefix('<') {
                (ReqOp::Lt, r)
            } else if let Some(r) = clause.strip_prefix('^') {
                (ReqOp::Caret, r)
            } else if let Some(r) = clause.strip_prefix('~') {
                (ReqOp::Tilde, r)
            } else if let Some(r) = clause.strip_prefix('=') {
                (ReqOp::Exact, r)
            } else {
                (ReqOp::Exact, clause)
            };
            let ver = SemVer::parse(rest.trim())?;
            clauses.push(ReqClause { op, ver });
        }
        Ok(Self {
            raw: trimmed.to_string(),
            clauses,
        })
    }

    pub fn matches(&self, ver: &SemVer) -> bool {
        self.clauses.iter().all(|c| c.matches(*ver))
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ContentHash(pub [u8; 32]);

impl ContentHash {
    pub const ZERO: Self = Self([0u8; 32]);

    pub const fn is_zero(self) -> bool {
        let mut i = 0;
        while i < 32 {
            if self.0[i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(64);
        for b in self.0 {
            out.push(HEX_LOWER[(b >> 4) as usize]);
            out.push(HEX_LOWER[(b & 0x0f) as usize]);
        }
        out
    }

    pub fn short_hex(self) -> String {
        let mut out = String::with_capacity(16);
        for &b in &self.0[..8] {
            out.push(HEX_LOWER[(b >> 4) as usize]);
            out.push(HEX_LOWER[(b & 0x0f) as usize]);
        }
        out
    }

    pub fn from_hex(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.len() != 64 {
            return Err(format!(
                "invalid SHA-256 hex length {} (expected 64)",
                trimmed.len()
            ));
        }
        let bytes = trimmed.as_bytes();
        let mut out = [0u8; 32];
        for i in 0..32 {
            let hi = hex_nibble(bytes[i * 2])?;
            let lo = hex_nibble(bytes[i * 2 + 1])?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }
}

const HEX_LOWER: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex character '{}'", char::from(b))),
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation with zero external dependencies.
pub fn sha256(data: &[u8]) -> ContentHash {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    ContentHash(out)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackageMeta {
    pub name: String,
    pub version: SemVer,
    pub content_hash: ContentHash,
}

impl PackageMeta {
    pub fn new(name: impl Into<String>, version: SemVer, content_hash: ContentHash) -> Self {
        Self {
            name: name.into(),
            version,
            content_hash,
        }
    }

    pub fn default_unnamed() -> Self {
        Self {
            name: "app".to_string(),
            version: SemVer::ZERO_ONE_ZERO,
            content_hash: ContentHash::ZERO,
        }
    }

    pub fn store_key(&self) -> String {
        format!(
            "{}-{}-{}",
            self.content_hash.short_hex(),
            self.name,
            self.version
        )
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!("invalid package metadata name '{}'", self.name));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaNeed {
    pub name: String,
    pub version_req: String,
    pub preferred_hash: ContentHash,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynaImport {
    pub need_idx: u32,
    pub symbol: String,
    pub abi_fingerprint: i64,
    pub slot_seg_idx: u32,
    pub slot_offset: i64,
}

pub(crate) fn validate_import_tables(
    needs: &[DynaNeed],
    imports: &[DynaImport],
    seg_count: usize,
    seg_info: &[(bool, i64)],
) -> Result<(), String> {
    if !imports.is_empty() && needs.is_empty() {
        return Err("dynamic imports exist with no dynamic library dependencies".into());
    }
    for (idx, need) in needs.iter().enumerate() {
        if need.name.is_empty()
            || !need
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "invalid dynamic dependency name '{}' at index {idx}",
                need.name
            ));
        }
        VersionReq::parse(&need.version_req).map_err(|e| {
            format!(
                "invalid SemVer requirement for dependency '{}': {e}",
                need.name
            )
        })?;
    }
    for imp in imports {
        if (imp.need_idx as usize) >= needs.len() {
            return Err(format!(
                "dynamic import '{}' references out-of-range need_idx {}",
                imp.symbol, imp.need_idx
            ));
        }
        if imp.symbol.is_empty() {
            return Err("empty symbol name in dynamic import table".into());
        }
        let seg_i = imp.slot_seg_idx as usize;
        if seg_i >= seg_count {
            return Err(format!(
                "dynamic import '{}' references out-of-range slot segment {}",
                imp.symbol, imp.slot_seg_idx
            ));
        }
        let (is_rw, mem_size) = seg_info[seg_i];
        if !is_rw {
            return Err(format!(
                "dynamic import '{}' slot segment {} must be read-write",
                imp.symbol, imp.slot_seg_idx
            ));
        }
        if imp.slot_offset < 0 || imp.slot_offset + 27 > mem_size {
            return Err(format!(
                "dynamic import '{}' slot offset {} + 27 exceeds segment {} size {mem_size}",
                imp.symbol, imp.slot_offset, imp.slot_seg_idx
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_matching_and_sha256_vectors() {
        assert_eq!(SemVer::parse("1.2.3").unwrap(), SemVer::new(1, 2, 3));
        assert!(SemVer::parse("01.2.3").is_err());
        assert!(SemVer::parse("1.2").is_err());

        let caret = VersionReq::parse("^1.2.3").unwrap();
        assert!(caret.matches(&SemVer::new(1, 2, 3)));
        assert!(caret.matches(&SemVer::new(1, 9, 0)));
        assert!(!caret.matches(&SemVer::new(2, 0, 0)));
        assert!(!caret.matches(&SemVer::new(1, 2, 2)));

        let caret_zero = VersionReq::parse("^0.2.3").unwrap();
        assert!(caret_zero.matches(&SemVer::new(0, 2, 9)));
        assert!(!caret_zero.matches(&SemVer::new(0, 3, 0)));

        let range = VersionReq::parse(">=1.0.0, <1.5.0").unwrap();
        assert!(range.matches(&SemVer::new(1, 4, 9)));
        assert!(!range.matches(&SemVer::new(1, 5, 0)));

        let star = VersionReq::parse("*").unwrap();
        assert!(star.matches(&SemVer::new(9, 8, 7)));

        assert_eq!(
            sha256(b"").to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256(b"abc").to_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
