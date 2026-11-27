//! Host capability interface, deterministic in-memory host, and sandboxed OS host.

use std::collections::BTreeMap;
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

fn normalized_key(path: &str) -> Result<String, SysError> {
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

#[derive(Clone, Debug)]
struct MemDir {
    read_only: bool,
    files: BTreeMap<String, Vec<u8>>,
    /// Optional synthetic file sizes for testing `SYS_STAT`/`SYS_SEEK` `EOVERFLOW`.
    synthetic_sizes: BTreeMap<String, u64>,
}

#[derive(Clone, Debug)]
enum MemFd {
    Stdin {
        pos: usize,
    },
    Stdout,
    Stderr,
    File {
        dir_id: usize,
        key: String,
        pos: u64,
        read: bool,
        write: bool,
        append: bool,
    },
}

/// Default per-file memory cap (64 MiB) for `MemoryHost` to avoid unbounded host allocation.
const DEFAULT_MEMORY_HOST_MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Deterministic, zero-dependency, in-memory host backend for tests and embedding.
#[derive(Clone, Debug)]
pub struct MemoryHost {
    stdin: Vec<u8>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    dirs: Vec<MemDir>,
    fds: BTreeMap<i64, MemFd>,
    args: Vec<String>,
    monotonic: (i128, i128),
    monotonic_step_ns: i128,
    realtime: (i128, i128),
    argc_override: Option<i128>,
    argv_len_overrides: BTreeMap<usize, i128>,
    max_file_bytes: usize,
    /// Optional injected I/O failure for testing `EIO`.
    fail_next_io: bool,
}

impl Default for MemoryHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryHost {
    pub fn new() -> Self {
        let mut fds = BTreeMap::new();
        fds.insert(0, MemFd::Stdin { pos: 0 });
        fds.insert(1, MemFd::Stdout);
        fds.insert(2, MemFd::Stderr);
        Self {
            stdin: Vec::new(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            dirs: Vec::new(),
            fds,
            args: Vec::new(),
            monotonic: (0, 0),
            monotonic_step_ns: 0,
            realtime: (0, 0),
            argc_override: None,
            argv_len_overrides: BTreeMap::new(),
            max_file_bytes: DEFAULT_MEMORY_HOST_MAX_FILE_BYTES,
            fail_next_io: false,
        }
    }

    pub fn set_max_file_bytes(&mut self, max_bytes: usize) {
        self.max_file_bytes = max_bytes;
    }

    pub fn set_stdin(&mut self, data: impl Into<Vec<u8>>) {
        self.stdin = data.into();
        if let Some(MemFd::Stdin { pos }) = self.fds.get_mut(&0) {
            *pos = 0;
        }
    }

    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    pub fn stderr(&self) -> &[u8] {
        &self.stderr
    }

    pub fn set_args(&mut self, args: Vec<String>) {
        self.args = args;
    }

    pub fn set_monotonic(&mut self, sec: i128, subsec_ns: i128, step_ns: i128) {
        self.monotonic = (sec, subsec_ns);
        self.monotonic_step_ns = step_ns;
    }

    pub fn set_realtime(&mut self, sec: i128, subsec_ns: i128) {
        self.realtime = (sec, subsec_ns);
    }

    pub fn set_argc_override(&mut self, argc: Option<i128>) {
        self.argc_override = argc;
    }

    pub fn set_argv_len_override(&mut self, index: usize, len: i128) {
        self.argv_len_overrides.insert(index, len);
    }

    pub fn set_fail_next_io(&mut self, fail: bool) {
        self.fail_next_io = fail;
    }

    pub fn mount_dir(&mut self, read_only: bool) -> i64 {
        let id = self.dirs.len() as i64;
        self.dirs.push(MemDir {
            read_only,
            files: BTreeMap::new(),
            synthetic_sizes: BTreeMap::new(),
        });
        id
    }

    pub fn insert_file(
        &mut self,
        dir_id: i64,
        path: &str,
        data: impl Into<Vec<u8>>,
    ) -> Result<(), SysError> {
        let dir = self.dir_mut(dir_id)?;
        let key = normalized_key(path)?;
        dir.files.insert(key, data.into());
        Ok(())
    }

    pub fn set_synthetic_file_size(
        &mut self,
        dir_id: i64,
        path: &str,
        size: u64,
    ) -> Result<(), SysError> {
        let dir = self.dir_mut(dir_id)?;
        let key = normalized_key(path)?;
        dir.files.entry(key.clone()).or_default();
        dir.synthetic_sizes.insert(key, size);
        Ok(())
    }

    pub fn read_file(&self, dir_id: i64, path: &str) -> Option<&[u8]> {
        let idx = usize::try_from(dir_id).ok()?;
        let key = normalized_key(path).ok()?;
        self.dirs.get(idx)?.files.get(&key).map(Vec::as_slice)
    }

    fn dir_mut(&mut self, dir_id: i64) -> Result<&mut MemDir, SysError> {
        usize::try_from(dir_id)
            .ok()
            .and_then(|idx| self.dirs.get_mut(idx))
            .ok_or(SysError::Enoent)
    }

    fn alloc_fd(&self) -> i64 {
        let mut fd = 3;
        while self.fds.contains_key(&fd) {
            fd += 1;
        }
        fd
    }

    fn file_len(&self, dir_id: usize, key: &str) -> u64 {
        let dir = &self.dirs[dir_id];
        let actual = dir.files.get(key).map_or(0, |v| v.len() as u64);
        dir.synthetic_sizes
            .get(key)
            .copied()
            .unwrap_or(actual)
            .max(actual)
    }
}

impl Host for MemoryHost {
    fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        if self.fail_next_io {
            self.fail_next_io = false;
            return Err(SysError::Eio);
        }
        match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            MemFd::Stdin { pos } => {
                let avail = &self.stdin[*pos..];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                *pos += n;
                Ok(n)
            }
            MemFd::Stdout | MemFd::Stderr => Err(SysError::Ebadf),
            MemFd::File {
                dir_id,
                key,
                pos,
                read,
                ..
            } => {
                if !*read {
                    return Err(SysError::Ebadf);
                }
                let data = self.dirs[*dir_id].files.get(key).ok_or(SysError::Eio)?;
                let start = usize::try_from(*pos).unwrap_or(data.len()).min(data.len());
                let avail = &data[start..];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                *pos += n as u64;
                Ok(n)
            }
        }
    }

    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        if self.fail_next_io {
            self.fail_next_io = false;
            return Err(SysError::Eio);
        }
        match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            MemFd::Stdout => {
                self.stdout.extend_from_slice(buf);
                Ok(buf.len())
            }
            MemFd::Stderr => {
                self.stderr.extend_from_slice(buf);
                Ok(buf.len())
            }
            MemFd::Stdin { .. } => Err(SysError::Ebadf),
            MemFd::File {
                dir_id,
                key,
                pos,
                write,
                append,
                ..
            } => {
                if !*write {
                    return Err(SysError::Ebadf);
                }
                if buf.is_empty() {
                    return Ok(0);
                }
                let data = self.dirs[*dir_id].files.get_mut(key).ok_or(SysError::Eio)?;
                let start = if *append {
                    data.len()
                } else {
                    usize::try_from(*pos).map_err(|_| SysError::Enomem)?
                };
                let end = start.checked_add(buf.len()).ok_or(SysError::Enomem)?;
                if end > self.max_file_bytes {
                    return Err(SysError::Enomem);
                }
                if end > data.len() {
                    data.try_reserve(end - data.len())
                        .map_err(|_| SysError::Enomem)?;
                    data.resize(end, 0);
                }
                data[start..end].copy_from_slice(buf);
                *pos = end as u64;
                Ok(buf.len())
            }
        }
    }

    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
        let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
        let dir = self.dirs.get_mut(idx).ok_or(SysError::Enoent)?;
        let key = normalized_key(path)?;
        if dir.read_only && flags.needs_write_access() {
            return Err(SysError::Eacces);
        }
        let exists = dir.files.contains_key(&key);
        if !exists {
            if !flags.create {
                return Err(SysError::Enoent);
            }
            dir.files.insert(key.clone(), Vec::new());
        } else if flags.truncate {
            dir.files.get_mut(&key).unwrap().clear();
            dir.synthetic_sizes.remove(&key);
        }
        let fd = self.alloc_fd();
        self.fds.insert(
            fd,
            MemFd::File {
                dir_id: idx,
                key,
                pos: 0,
                read: flags.read,
                write: flags.write,
                append: flags.append,
            },
        );
        Ok(fd)
    }

    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        self.fds.remove(&fd).map(|_| ()).ok_or(SysError::Ebadf)
    }

    fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
        let (dir_id, key, cur) = match self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::Stdin { .. } | MemFd::Stdout | MemFd::Stderr => return Err(SysError::Espipe),
            MemFd::File {
                dir_id, key, pos, ..
            } => (*dir_id, key.clone(), *pos),
        };
        let base = match whence {
            SeekWhence::Set => 0_i128,
            SeekWhence::Cur => i128::from(cur),
            SeekWhence::End => i128::from(self.file_len(dir_id, &key)),
        };
        let target = base + i128::from(offset);
        if target < 0 {
            return Err(SysError::Einval);
        }
        if target > i128::from(H) {
            return Err(SysError::Eoverflow);
        }
        if let Some(MemFd::File { pos, .. }) = self.fds.get_mut(&fd) {
            *pos = target as u64;
        }
        Ok(target as i64)
    }

    fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
        match self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::Stdin { .. } | MemFd::Stdout | MemFd::Stderr => Ok(Stat {
                size: 0,
                kind: FileKind::Stream,
            }),
            MemFd::File { dir_id, key, .. } => {
                let len = i128::from(self.file_len(*dir_id, key));
                if len > i128::from(H) {
                    return Err(SysError::Eoverflow);
                }
                Ok(Stat {
                    size: len as i64,
                    kind: FileKind::Regular,
                })
            }
        }
    }

    fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError> {
        match id {
            ClockId::Monotonic => {
                let ts = Timestamp::normalized(self.monotonic.0, self.monotonic.1)?;
                self.monotonic.1 += self.monotonic_step_ns;
                Ok(ts)
            }
            ClockId::Realtime => Timestamp::normalized(self.realtime.0, self.realtime.1),
        }
    }

    fn args(&self) -> &[String] {
        &self.args
    }

    fn argc(&self) -> Result<i64, SysError> {
        let count = self.argc_override.unwrap_or(self.args.len() as i128);
        if count < 0 || count > i128::from(H) {
            return Err(SysError::Eoverflow);
        }
        Ok(count as i64)
    }

    fn argv_len(&self, index: i64) -> Result<i64, SysError> {
        let count = self.argc_override.unwrap_or(self.args.len() as i128);
        if index < 0 || i128::from(index) >= count {
            return Err(SysError::Einval);
        }
        let idx = usize::try_from(index).map_err(|_| SysError::Einval)?;
        let len = self
            .argv_len_overrides
            .get(&idx)
            .copied()
            .unwrap_or_else(|| self.args.get(idx).map_or(0, |s| s.len() as i128));
        if len < 0 || len > i128::from(H) {
            return Err(SysError::Eoverflow);
        }
        Ok(len as i64)
    }
}

#[cfg(feature = "std-host")]
pub use std_host::{MountedDir, StdHost};

#[cfg(feature = "std-host")]
mod std_host {
    use std::collections::BTreeMap;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::path::Path;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use cap_std::ambient_authority;
    use cap_std::fs::{Dir, File, OpenOptions};

    use super::{
        validate_relative_path, ClockId, FileKind, Host, OpenFlags, SeekWhence, Stat, SysError,
        Timestamp,
    };
    use crate::core::H;

    pub struct MountedDir {
        dir: Dir,
        read_only: bool,
    }

    impl MountedDir {
        pub fn open(path: &Path, read_only: bool) -> io::Result<Self> {
            let dir = Dir::open_ambient_dir(path, ambient_authority())?;
            Ok(Self { dir, read_only })
        }
    }

    enum StdFd {
        Stdin(Box<dyn Read>),
        Stdout(Box<dyn Write>),
        Stderr(Box<dyn Write>),
        File { file: File, read: bool, write: bool },
    }

    /// Capability-sandboxed host backed by `cap-std = "4.0.3"`.
    pub struct StdHost {
        dirs: Vec<MountedDir>,
        fds: BTreeMap<i64, StdFd>,
        args: Vec<String>,
        start: Instant,
    }

    impl StdHost {
        pub fn new(
            stdin: Box<dyn Read>,
            stdout: Box<dyn Write>,
            stderr: Box<dyn Write>,
            dirs: Vec<MountedDir>,
            args: Vec<String>,
        ) -> Self {
            let mut fds = BTreeMap::new();
            fds.insert(0, StdFd::Stdin(stdin));
            fds.insert(1, StdFd::Stdout(stdout));
            fds.insert(2, StdFd::Stderr(stderr));
            Self {
                dirs,
                fds,
                args,
                start: Instant::now(),
            }
        }

        pub fn stdio(dirs: Vec<MountedDir>, args: Vec<String>) -> Self {
            Self::new(
                Box::new(io::stdin()),
                Box::new(io::stdout()),
                Box::new(io::stderr()),
                dirs,
                args,
            )
        }

        fn alloc_fd(&self) -> i64 {
            let mut fd = 3;
            while self.fds.contains_key(&fd) {
                fd += 1;
            }
            fd
        }
    }

    fn map_io_error(error: io::Error) -> SysError {
        match error.kind() {
            io::ErrorKind::NotFound => SysError::Enoent,
            io::ErrorKind::PermissionDenied => SysError::Eacces,
            io::ErrorKind::AlreadyExists => SysError::Eexist,
            io::ErrorKind::InvalidInput => SysError::Einval,
            _ => SysError::Eio,
        }
    }

    impl Host for StdHost {
        fn read(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
            match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
                StdFd::Stdin(reader) => {
                    if buf.is_empty() {
                        return Ok(0);
                    }
                    reader.read(buf).map_err(map_io_error)
                }
                StdFd::Stdout(_) | StdFd::Stderr(_) => Err(SysError::Ebadf),
                StdFd::File { file, read, .. } => {
                    if !*read {
                        return Err(SysError::Ebadf);
                    }
                    if buf.is_empty() {
                        return Ok(0);
                    }
                    file.read(buf).map_err(map_io_error)
                }
            }
        }

        fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
            match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
                StdFd::Stdout(writer) | StdFd::Stderr(writer) => {
                    if buf.is_empty() {
                        return Ok(0);
                    }
                    let n = writer.write(buf).map_err(map_io_error)?;
                    writer.flush().map_err(map_io_error)?;
                    Ok(n)
                }
                StdFd::Stdin(_) => Err(SysError::Ebadf),
                StdFd::File { file, write, .. } => {
                    if !*write {
                        return Err(SysError::Ebadf);
                    }
                    if buf.is_empty() {
                        return Ok(0);
                    }
                    file.write(buf).map_err(map_io_error)
                }
            }
        }

        fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
            let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
            let mounted = self.dirs.get(idx).ok_or(SysError::Enoent)?;
            let rel = validate_relative_path(path)?;
            if mounted.read_only && flags.needs_write_access() {
                return Err(SysError::Eacces);
            }
            let mut opts = OpenOptions::new();
            opts.read(flags.read)
                .write(flags.write)
                .create(flags.create)
                .truncate(flags.truncate)
                .append(flags.append);
            let file = mounted.dir.open_with(&rel, &opts).map_err(map_io_error)?;
            let fd = self.alloc_fd();
            self.fds.insert(
                fd,
                StdFd::File {
                    file,
                    read: flags.read,
                    write: flags.write,
                },
            );
            Ok(fd)
        }

        fn close(&mut self, fd: i64) -> Result<(), SysError> {
            self.fds.remove(&fd).map(|_| ()).ok_or(SysError::Ebadf)
        }

        fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
            let file = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
                StdFd::Stdin(_) | StdFd::Stdout(_) | StdFd::Stderr(_) => {
                    return Err(SysError::Espipe);
                }
                StdFd::File { file, .. } => file,
            };
            let base = match whence {
                SeekWhence::Set => 0_i128,
                SeekWhence::Cur => i128::from(file.stream_position().map_err(map_io_error)?),
                SeekWhence::End => i128::from(file.metadata().map_err(map_io_error)?.len()),
            };
            let target = base + i128::from(offset);
            if target < 0 {
                return Err(SysError::Einval);
            }
            if target > i128::from(H) {
                return Err(SysError::Eoverflow);
            }
            let new_pos = file
                .seek(SeekFrom::Start(target as u64))
                .map_err(map_io_error)?;
            if i128::from(new_pos) > i128::from(H) {
                return Err(SysError::Eoverflow);
            }
            Ok(new_pos as i64)
        }

        fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
            match self.fds.get(&fd).ok_or(SysError::Ebadf)? {
                StdFd::Stdin(_) | StdFd::Stdout(_) | StdFd::Stderr(_) => Ok(Stat {
                    size: 0,
                    kind: FileKind::Stream,
                }),
                StdFd::File { file, .. } => {
                    let meta = file.metadata().map_err(map_io_error)?;
                    let len = i128::from(meta.len());
                    if len > i128::from(H) {
                        return Err(SysError::Eoverflow);
                    }
                    let kind = if meta.is_file() {
                        FileKind::Regular
                    } else {
                        FileKind::Other
                    };
                    Ok(Stat {
                        size: len as i64,
                        kind,
                    })
                }
            }
        }

        fn clock(&mut self, id: ClockId) -> Result<Timestamp, SysError> {
            match id {
                ClockId::Monotonic => {
                    let elapsed = self.start.elapsed();
                    Timestamp::normalized(
                        i128::from(elapsed.as_secs()),
                        i128::from(elapsed.subsec_nanos()),
                    )
                }
                ClockId::Realtime => match SystemTime::now().duration_since(UNIX_EPOCH) {
                    Ok(dur) => Timestamp::normalized(
                        i128::from(dur.as_secs()),
                        i128::from(dur.subsec_nanos()),
                    ),
                    Err(err) => {
                        let dur = err.duration();
                        Timestamp::normalized(
                            -i128::from(dur.as_secs()),
                            -i128::from(dur.subsec_nanos()),
                        )
                    }
                },
            }
        }

        fn args(&self) -> &[String] {
            &self.args
        }
    }
}
