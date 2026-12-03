use std::collections::BTreeMap;

use crate::core::H;
use crate::dyna::DynaImage;
use crate::pkg_meta::DynaNeed;

use super::{
    ClockId, FileKind, Host, OpenFlags, SeekWhence, Stat, SysError, Timestamp, normalized_key,
    pick_best_dyna_candidate,
};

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
    dyna_dirs: Vec<BTreeMap<String, Vec<u8>>>,
    dyna_stores: Vec<BTreeMap<String, Vec<u8>>>,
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
            dyna_dirs: Vec::new(),
            dyna_stores: Vec::new(),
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

    pub fn mount_dyna_dir(&mut self) -> i64 {
        let id = self.dyna_dirs.len() as i64;
        self.dyna_dirs.push(BTreeMap::new());
        id
    }

    pub fn mount_dyna_store(&mut self) -> i64 {
        let id = self.dyna_stores.len() as i64;
        self.dyna_stores.push(BTreeMap::new());
        id
    }

    pub fn insert_store_dyna(
        &mut self,
        store_id: i64,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<String, SysError> {
        let idx = usize::try_from(store_id).map_err(|_| SysError::Enoent)?;
        let store = self.dyna_stores.get_mut(idx).ok_or(SysError::Enoent)?;
        let raw: Vec<u8> = bytes.into();
        let mut img = DynaImage::from_bytes(&raw).map_err(|_| SysError::Einval)?;
        if img.meta.content_hash.is_zero() {
            img.meta.content_hash = img.compute_content_hash().map_err(|_| SysError::Einval)?;
        }
        let key = format!("{}/{}.dyna", img.meta.store_key(), img.meta.name);
        store.insert(key.clone(), raw);
        Ok(key)
    }

    pub fn insert_dyna(
        &mut self,
        dir_id: i64,
        path: &str,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<(), SysError> {
        let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
        let dir = self.dyna_dirs.get_mut(idx).ok_or(SysError::Enoent)?;
        let key = normalized_key(path)?;
        dir.insert(key, bytes.into());
        Ok(())
    }

    pub fn mount_dyna(&mut self, path: &str, bytes: impl Into<Vec<u8>>) -> i64 {
        if self.dyna_dirs.is_empty() {
            self.mount_dyna_dir();
        }
        self.insert_dyna(0, path, bytes)
            .expect("valid relative .dyna path in test mount");
        0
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

    fn load_dyna(&mut self, dir_id: i64, path: &str) -> Result<(String, Vec<u8>), SysError> {
        let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
        let dir = self.dyna_dirs.get(idx).ok_or(SysError::Enoent)?;
        let key = normalized_key(path)?;
        let bytes = dir.get(&key).ok_or(SysError::Enoent)?.clone();
        Ok((format!("mem:{idx}:{key}"), bytes))
    }

    fn resolve_dyna_need(&mut self, need: &DynaNeed) -> Result<(String, Vec<u8>), SysError> {
        let mut candidates: Vec<(String, &[u8])> = Vec::new();
        for (idx, store) in self.dyna_stores.iter().enumerate() {
            for (k, bytes) in store {
                candidates.push((format!("mem-store:{idx}:{k}"), bytes.as_slice()));
            }
        }
        for (idx, dir) in self.dyna_dirs.iter().enumerate() {
            for (k, bytes) in dir {
                candidates.push((format!("mem:{idx}:{k}"), bytes.as_slice()));
            }
        }
        pick_best_dyna_candidate(need, candidates)
    }
}
