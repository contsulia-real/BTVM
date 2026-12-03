use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, OpenOptions};

use super::{
    ClockId, FileKind, Host, OpenFlags, SeekWhence, Stat, SysError, Timestamp,
    pick_best_dyna_candidate, validate_relative_path,
};
use crate::core::H;
use crate::pkg_meta::DynaNeed;

const MAX_STD_DYNA_BYTES: u64 = 64 * 1024 * 1024;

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

pub struct MountedDynaDir {
    dir: Dir,
    canon_root: PathBuf,
}

impl MountedDynaDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        let canon_root = fs::canonicalize(path)?;
        let dir = Dir::open_ambient_dir(&canon_root, ambient_authority())?;
        Ok(Self { dir, canon_root })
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
    dyna_dirs: Vec<MountedDynaDir>,
    dyna_stores: Vec<MountedDynaDir>,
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
            dyna_dirs: Vec::new(),
            dyna_stores: Vec::new(),
            fds,
            args,
            start: Instant::now(),
        }
    }

    pub fn with_dyna_dirs(mut self, dyna_dirs: Vec<MountedDynaDir>) -> Self {
        self.dyna_dirs = dyna_dirs;
        self
    }

    pub fn add_dyna_dir(&mut self, dir: MountedDynaDir) {
        self.dyna_dirs.push(dir);
    }

    pub fn with_dyna_stores(mut self, dyna_stores: Vec<MountedDynaDir>) -> Self {
        self.dyna_stores = dyna_stores;
        self
    }

    pub fn add_dyna_store(&mut self, store: MountedDynaDir) {
        self.dyna_stores.push(store);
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
                Ok(dur) => {
                    Timestamp::normalized(i128::from(dur.as_secs()), i128::from(dur.subsec_nanos()))
                }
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

    fn load_dyna(&mut self, dir_id: i64, path: &str) -> Result<(String, Vec<u8>), SysError> {
        let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
        let mounted = self.dyna_dirs.get(idx).ok_or(SysError::Enoent)?;
        let rel = validate_relative_path(path)?;
        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = mounted.dir.open_with(&rel, &opts).map_err(map_io_error)?;
        let meta = file.metadata().map_err(map_io_error)?;
        if meta.len() > MAX_STD_DYNA_BYTES {
            return Err(SysError::Enomem);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_STD_DYNA_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(map_io_error)?;
        if bytes.len() as u64 > MAX_STD_DYNA_BYTES {
            return Err(SysError::Enomem);
        }
        let canon_key = mounted.canon_root.join(&rel).to_string_lossy().into_owned();
        Ok((canon_key, bytes))
    }

    fn resolve_dyna_need(&mut self, need: &DynaNeed) -> Result<(String, Vec<u8>), SysError> {
        let read_bounded = |dir: &Dir, rel: &Path| -> Option<Vec<u8>> {
            let mut opts = OpenOptions::new();
            opts.read(true);
            let file = dir.open_with(rel, &opts).ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || meta.len() > MAX_STD_DYNA_BYTES {
                return None;
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            file.take(MAX_STD_DYNA_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            (bytes.len() as u64 <= MAX_STD_DYNA_BYTES).then_some(bytes)
        };

        let mut raw_candidates: Vec<(String, Vec<u8>)> = Vec::new();
        let pkg_file = format!("{}.dyna", need.name);

        for store in &self.dyna_stores {
            if let Ok(entries) = store.dir.entries() {
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    let entry_name = entry.file_name();
                    if ft.is_dir() {
                        let rel = Path::new(&entry_name).join(&pkg_file);
                        if let Some(bytes) = read_bounded(&store.dir, &rel) {
                            let canon = store.canon_root.join(&rel).to_string_lossy().into_owned();
                            raw_candidates.push((canon, bytes));
                        }
                    } else if ft.is_file()
                        && Path::new(&entry_name)
                            .extension()
                            .is_some_and(|e| e == "dyna")
                        && let Some(bytes) = read_bounded(&store.dir, Path::new(&entry_name))
                    {
                        let canon = store
                            .canon_root
                            .join(&entry_name)
                            .to_string_lossy()
                            .into_owned();
                        raw_candidates.push((canon, bytes));
                    }
                }
            }
        }

        for dir in &self.dyna_dirs {
            if let Ok(entries) = dir.dir.entries() {
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    let entry_name = entry.file_name();
                    if ft.is_file()
                        && Path::new(&entry_name)
                            .extension()
                            .is_some_and(|e| e == "dyna")
                        && let Some(bytes) = read_bounded(&dir.dir, Path::new(&entry_name))
                    {
                        let canon = dir
                            .canon_root
                            .join(&entry_name)
                            .to_string_lossy()
                            .into_owned();
                        raw_candidates.push((canon, bytes));
                    }
                }
            }
        }

        pick_best_dyna_candidate(
            need,
            raw_candidates
                .iter()
                .map(|(k, b)| (k.clone(), b.as_slice())),
        )
    }
}
