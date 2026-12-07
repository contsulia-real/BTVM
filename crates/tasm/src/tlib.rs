//! Precompiled static library (`.tlib`) container, relocatable object assembler, and static linker
//! per `docs/BTVM-Library-Specification.md` §3.

use std::fmt;

use btvm::core::Trit;
use btvm::memory::Permissions;
use btvm::pkg_meta::{ContentHash, DynaNeed, PackageMeta};
use btvm::tef::TefError;

use crate::assembler::AsmError;

mod codec;
mod linker;
mod object;
#[cfg(test)]
mod tests;

pub(crate) use linker::merge_live_dyna_tables;
pub use linker::{LinkUnit, link_to_tef, link_to_tef_with_meta};
pub use object::{DebugVar, assemble_object, assemble_object_with_vars};

/// Distinct 9-trit magic header identifying precompiled `.tlib` archives.
pub const TLIB_MAGIC: [Trit; 9] = [1, -1, 1, 0, -1, 1, 1, 0, -1];
/// Format version for baseline `.tlib` archives (`+1`).
pub const TLIB_VERSION: i64 = 1;
/// Extended `.tlib` version carrying package metadata and dynamic library import tables (`+2`).
pub const TLIB_VERSION_V2: i64 = 2;
/// Exact header width in trits (`magic(9T) + version(6T) + counts(12T+12T+15T+15T)`).
pub const TLIB_HEADER_TRITS: usize = 69;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SectionKind {
    Code,
    RoData,
    Data,
    Bss,
}

impl SectionKind {
    /// Returns the memory permissions corresponding to this section kind.
    pub const fn perms(self) -> Permissions {
        match self {
            Self::Code => Permissions {
                read: true,
                write: false,
                exec: true,
            },
            Self::RoData => Permissions {
                read: true,
                write: false,
                exec: false,
            },
            Self::Data | Self::Bss => Permissions {
                read: true,
                write: true,
                exec: false,
            },
        }
    }

    pub const fn tag_str(self) -> &'static str {
        match self {
            Self::Code => "rx",
            Self::RoData => "r",
            Self::Data => "rw",
            Self::Bss => "bss",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibSection {
    pub name: String,
    pub kind: SectionKind,
    pub memory_size: i64,
    pub data: Vec<Trit>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibExport {
    pub name: String,
    pub section: u32,
    pub offset: i64,
    pub abi_fingerprint: i64,
    pub metadata: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibImport {
    pub name: String,
    pub abi_fingerprint: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelocTarget {
    Section(u32),
    Export(u32),
    Import(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelocKind {
    Abs27,
    Abs9,
    Rel27,
    Rel9,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibReloc {
    pub section: u32,
    pub offset: i64,
    pub target: RelocTarget,
    pub kind: RelocKind,
    pub addend: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StubKind {
    InterfaceHeader,
    GenericTemplate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibStub {
    pub module_path: Vec<String>,
    pub kind: StubKind,
    pub content: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibDynaImport {
    pub need_idx: u32,
    pub symbol: String,
    pub abi_fingerprint: i64,
    pub section: u32,
    pub offset: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlibArchive {
    pub meta: PackageMeta,
    pub sections: Vec<TlibSection>,
    pub exports: Vec<TlibExport>,
    pub imports: Vec<TlibImport>,
    pub relocs: Vec<TlibReloc>,
    pub stubs: Vec<TlibStub>,
    pub dyna_needs: Vec<DynaNeed>,
    pub dyna_imports: Vec<TlibDynaImport>,
}

impl Default for TlibArchive {
    fn default() -> Self {
        Self {
            meta: PackageMeta::default_unnamed(),
            sections: Vec::new(),
            exports: Vec::new(),
            imports: Vec::new(),
            relocs: Vec::new(),
            stubs: Vec::new(),
            dyna_needs: Vec::new(),
            dyna_imports: Vec::new(),
        }
    }
}

impl TlibArchive {
    pub fn format_version(&self) -> i64 {
        if self.meta == PackageMeta::default_unnamed()
            && self.dyna_needs.is_empty()
            && self.dyna_imports.is_empty()
        {
            TLIB_VERSION
        } else {
            TLIB_VERSION_V2
        }
    }

    pub fn compute_content_hash(&self) -> Result<ContentHash, TlibError> {
        let mut copy = self.clone();
        copy.meta.content_hash = ContentHash::ZERO;
        let bytes = copy.to_bytes()?;
        Ok(btvm::pkg_meta::sha256(&bytes))
    }

    pub fn finalize_hash(&mut self) -> Result<ContentHash, TlibError> {
        let hash = self.compute_content_hash()?;
        self.meta.content_hash = hash;
        Ok(hash)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TlibError {
    InvalidPackedByte {
        offset: usize,
        byte: u8,
    },
    NonzeroPadding {
        trit_offset: u128,
    },
    UnexpectedEof {
        required_trits: u128,
        remaining_trits: u128,
    },
    TrailingBytes {
        count: usize,
    },
    BadMagic,
    UnsupportedVersion(i64),
    InvalidFormat(String),
    DuplicateSymbol(String),
    UndefinedSymbol(String),
    AbiMismatch {
        symbol: String,
        expected: i64,
        actual: i64,
    },
    RelocOverflow {
        section: String,
        offset: i64,
        value: i128,
    },
    AddressSpaceOverflow,
    Tef(TefError),
    Asm(AsmError),
}

impl fmt::Display for TlibError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPackedByte { offset, byte } => {
                write!(f, "invalid 5-trit packed byte {byte} at offset {offset}")
            }
            Self::NonzeroPadding { trit_offset } => {
                write!(f, "non-zero padding trit at offset {trit_offset}")
            }
            Self::UnexpectedEof {
                required_trits,
                remaining_trits,
            } => write!(
                f,
                "unexpected end of .tlib stream (needed {required_trits} trits, {remaining_trits} remain)"
            ),
            Self::TrailingBytes { count } => {
                write!(f, "{count} trailing unused byte(s) in .tlib archive")
            }
            Self::BadMagic => f.write_str("invalid .tlib magic header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported .tlib version {v}"),
            Self::InvalidFormat(msg) => write!(f, "invalid .tlib archive: {msg}"),
            Self::DuplicateSymbol(sym) => write!(f, "duplicate exported symbol '{sym}'"),
            Self::UndefinedSymbol(sym) => write!(f, "undefined external symbol '{sym}'"),
            Self::AbiMismatch {
                symbol,
                expected,
                actual,
            } => write!(
                f,
                "27T ABI fingerprint mismatch for symbol '{symbol}': expected {expected}, found {actual}"
            ),
            Self::RelocOverflow {
                section,
                offset,
                value,
            } => write!(
                f,
                "relocation overflow in section '{section}' at offset {offset}: value {value} out of range"
            ),
            Self::AddressSpaceOverflow => {
                f.write_str("linked image exceeds BTVM 27T address space")
            }
            Self::Tef(e) => write!(f, "TEF error: {e}"),
            Self::Asm(e) => write!(f, "assembler error: {e}"),
        }
    }
}

impl std::error::Error for TlibError {}

impl From<TefError> for TlibError {
    fn from(e: TefError) -> Self {
        Self::Tef(e)
    }
}

impl From<AsmError> for TlibError {
    fn from(e: AsmError) -> Self {
        Self::Asm(e)
    }
}
