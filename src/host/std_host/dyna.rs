use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};

use crate::host::{SysError, pick_best_dyna_candidate, validate_relative_path};
use crate::pkg_meta::DynaNeed;

const MAX_STD_DYNA_BYTES: u64 = 64 * 1024 * 1024;

pub struct MountedDynaDir {
    pub(super) dir: Dir,
    pub(super) canon_root: PathBuf,
}

impl MountedDynaDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        let canon_root = fs::canonicalize(path)?;
        let dir = Dir::open_ambient_dir(&canon_root, ambient_authority())?;
        Ok(Self { dir, canon_root })
    }
}

fn read_bounded_dyna(dir: &Dir, rel: &Path) -> Option<Vec<u8>> {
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
}

impl super::StdHost {
    pub(super) fn load_dyna_impl(
        &mut self,
        dir_id: i64,
        path: &str,
    ) -> Result<(String, Vec<u8>), SysError> {
        let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
        let mounted = self.dyna_dirs.get(idx).ok_or(SysError::Enoent)?;
        let rel = validate_relative_path(path)?;
        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = mounted
            .dir
            .open_with(&rel, &opts)
            .map_err(super::map_io_error)?;
        let meta = file.metadata().map_err(super::map_io_error)?;
        if meta.len() > MAX_STD_DYNA_BYTES {
            return Err(SysError::Enomem);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_STD_DYNA_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(super::map_io_error)?;
        if bytes.len() as u64 > MAX_STD_DYNA_BYTES {
            return Err(SysError::Enomem);
        }
        let canon_key = mounted.canon_root.join(&rel).to_string_lossy().into_owned();
        Ok((canon_key, bytes))
    }

    pub(super) fn resolve_dyna_need_impl(
        &mut self,
        need: &DynaNeed,
    ) -> Result<(String, Vec<u8>), SysError> {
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
                        if let Some(bytes) = read_bounded_dyna(&store.dir, &rel) {
                            let canon = store.canon_root.join(&rel).to_string_lossy().into_owned();
                            raw_candidates.push((canon, bytes));
                        }
                    } else if ft.is_file()
                        && Path::new(&entry_name)
                            .extension()
                            .is_some_and(|e| e == "dyna")
                        && let Some(bytes) = read_bounded_dyna(&store.dir, Path::new(&entry_name))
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
                        && let Some(bytes) = read_bounded_dyna(&dir.dir, Path::new(&entry_name))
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
