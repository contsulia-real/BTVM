//! Host capability interface, deterministic in-memory host, and sandboxed OS host.

use std::fmt;
use std::path::PathBuf;

use crate::core::H;

/// Standard P2 syscall error codes written to `D_resp.status`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum SysError {
    Enosys = -1,
    Einval = -2,
    Efault = -3,
    Ebadf = -4,
    Enoent = -5,
    Eacces = -6,
    Eexist = -7,
    Enomem = -8,
    Eio = -9,
    Espipe = -10,
    Eoverflow = -11,
}

impl SysError {
    pub const fn code(self) -> i64 {
        self as i64
    }
}

impl fmt::Display for SysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} ({})", self.code())
    }
}

impl std::error::Error for SysError {}

/// Ternary `3^k` file-open flags for `SYS_OPEN`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub truncate: bool,
    pub append: bool,
}

impl OpenFlags {
    pub const O_READ: i64 = 1;
    pub const O_WRITE: i64 = 3;
    pub const O_CREATE: i64 = 9;
    pub const O_TRUNC: i64 = 27;
    pub const O_APPEND: i64 = 81;

    pub fn from_word(mut word: i64) -> Result<Self, SysError> {
        if word < 0 {
            return Err(SysError::Einval);
        }
        let mut bits = [false; 5];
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
        let flags = Self {
            read: bits[0],
            write: bits[1],
            create: bits[2],
            truncate: bits[3],
            append: bits[4],
        };
        if !flags.read && !flags.write {
            return Err(SysError::Einval);
        }
        if (flags.create || flags.truncate || flags.append) && !flags.write {
            return Err(SysError::Einval);
        }
        Ok(flags)
    }

    pub const fn needs_write_access(self) -> bool {
        self.write || self.create || self.truncate || self.append
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeekWhence {
    Set,
    Cur,
    End,
}

impl SeekWhence {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            0 => Ok(Self::Set),
            1 => Ok(Self::Cur),
            -1 => Ok(Self::End),
            _ => Err(SysError::Einval),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClockId {
    Monotonic,
    Realtime,
}

impl ClockId {
    pub fn from_word(word: i64) -> Result<Self, SysError> {
        match word {
            0 => Ok(Self::Monotonic),
            1 => Ok(Self::Realtime),
            _ => Err(SysError::Einval),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum FileKind {
    Other = -1,
    Regular = 0,
    Stream = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stat {
    pub size: i64,
    pub kind: FileKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timestamp {
    pub sec: i64,
    pub subsec_ns: i64,
}

impl Timestamp {
    /// Normalizes `(sec, subsec_ns)` into `sec + subsec_ns * 10^-9` with `0 <= subsec_ns < 10^9`.
    pub fn normalized(sec: i128, subsec_ns: i128) -> Result<Self, SysError> {
        const NANOS: i128 = 1_000_000_000;
        let carry = subsec_ns.div_euclid(NANOS);
        let ns = subsec_ns.rem_euclid(NANOS);
        let total_sec = sec.checked_add(carry).ok_or(SysError::Eoverflow)?;
        let limit = i128::from(H);
        if !(-limit..=limit).contains(&total_sec) {
            return Err(SysError::Eoverflow);
        }
        Ok(Self {
            sec: total_sec as i64,
            subsec_ns: ns as i64,
        })
    }
}

/// Validates and normalizes a sandbox-relative UTF-8 file path.
pub fn validate_relative_path(path: &str) -> Result<PathBuf, SysError> {
    if path.is_empty() || path.contains('\0') {
        return Err(SysError::Einval);
    }
    let bytes = path.as_bytes();
    if bytes[0] == b'/' || bytes[0] == b'\\' || bytes.get(1) == Some(&b':') {
        return Err(SysError::Eacces);
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(SysError::Eacces);
                }
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(SysError::Einval);
    }
    let mut normalized = PathBuf::new();
    for part in parts {
        normalized.push(part);
    }
    Ok(normalized)
}

pub(super) fn normalized_key(path: &str) -> Result<String, SysError> {
    let normalized = validate_relative_path(path)?;
    let mut key = String::new();
    for (i, comp) in normalized.iter().enumerate() {
        if i > 0 {
            key.push('/');
        }
        key.push_str(&comp.to_string_lossy());
    }
    Ok(key)
}

/// Pluggable host backend for BTVM P2 system calls.
///
/// Custom `Host` implementations must return values representable in a 27T balanced
/// integer (`[-H, H]`); the VM additionally enforces this range and reports `EOVERFLOW`
/// if any host return value exceeds `[-H, H]`.
pub trait Host {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError>;
    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError>;
    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError>;
    fn close(&mut self, fd: i64) -> Result<(), SysError>;
    fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError>;
    fn stat(&mut self, fd: i64) -> Result<Stat, SysError>;
    fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError>;
    fn args(&self) -> &[String];

    /// Returns the number of guest CLI arguments, checking 27T representability.
    fn argc(&self) -> Result<i64, SysError> {
        let count = self.args().len() as i128;
        if count > i128::from(H) {
            return Err(SysError::Eoverflow);
        }
        Ok(count as i64)
    }

    /// Returns the UTF-8 byte length of argument `index`, checking bounds and 27T representability.
    fn argv_len(&self, index: i64) -> Result<i64, SysError> {
        let count = self.argc()?;
        if index < 0 || index >= count {
            return Err(SysError::Einval);
        }
        let idx = usize::try_from(index).map_err(|_| SysError::Einval)?;
        let len = self.args().get(idx).ok_or(SysError::Einval)?.len() as i128;
        if len > i128::from(H) {
            return Err(SysError::Eoverflow);
        }
        Ok(len as i64)
    }

    /// Copies up to `dst.len()` UTF-8 bytes of argument `index` starting at byte `offset`.
    fn copy_argv(&self, index: i64, offset: usize, dst: &mut [u8]) -> Result<usize, SysError> {
        let total = self.argv_len(index)?;
        let idx = usize::try_from(index).map_err(|_| SysError::Einval)?;
        let bytes = self.args().get(idx).ok_or(SysError::Einval)?.as_bytes();
        let avail = bytes.len().min(total as usize);
        if offset >= avail || dst.is_empty() {
            return Ok(0);
        }
        let slice = &bytes[offset..avail];
        let n = dst.len().min(slice.len());
        dst[..n].copy_from_slice(&slice[..n]);
        Ok(n)
    }
}

mod memory_host;
#[cfg(feature = "std-host")]
mod std_host;

pub use memory_host::MemoryHost;
#[cfg(feature = "std-host")]
pub use std_host::{MountedDir, StdHost};
