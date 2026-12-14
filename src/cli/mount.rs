use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use crate::host::{MountedDir, MountedDynaDir};

use super::file_error;

pub(super) type MountedHostDirs = (Vec<MountedDir>, Vec<MountedDynaDir>, Vec<MountedDynaDir>);

fn default_system_store_dirs() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(raw) = std::env::var_os("TRIT_STORE")
        && !raw.is_empty()
    {
        candidates.push(PathBuf::from(raw));
    } else if let Some(home) = std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
    {
        candidates.push(PathBuf::from(home).join(".trit").join("store"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("dyna"));
        candidates.push(exe_dir.join("store"));
    }
    candidates.into_iter().filter(|p| p.is_dir()).collect()
}

pub(super) fn mount_host_dirs(
    input: &Path,
    dirs: Vec<(PathBuf, bool)>,
    dyna_dirs: Vec<PathBuf>,
    dyna_stores: Vec<PathBuf>,
    no_local_dyna: bool,
) -> Result<MountedHostDirs, Box<dyn Error>> {
    let mut mounted = Vec::with_capacity(dirs.len());
    for (path, read_only) in dirs {
        let dir = MountedDir::open(&path, read_only)
            .map_err(|e| file_error("open directory", &path, e))?;
        mounted.push(dir);
    }
    let mut mounted_dyna = Vec::with_capacity(dyna_dirs.len() + 1);
    for path in dyna_dirs {
        let dir =
            MountedDynaDir::open(&path).map_err(|e| file_error("open dyna directory", &path, e))?;
        mounted_dyna.push(dir);
    }
    let mut seen_stores = HashSet::new();
    let mut mounted_stores = Vec::with_capacity(dyna_stores.len() + 2);
    for path in dyna_stores {
        let dir = MountedDynaDir::open(&path)
            .map_err(|e| file_error("open store directory", &path, e))?;
        if let Ok(canon) = fs::canonicalize(&path) {
            seen_stores.insert(canon);
        }
        mounted_stores.push(dir);
    }
    if !no_local_dyna {
        let parent = input
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if parent.is_dir()
            && let Ok(local_dir) = MountedDynaDir::open(parent)
        {
            mounted_dyna.push(local_dir);
        }
        let local_store = parent.join("dyna");
        if local_store.is_dir()
            && fs::canonicalize(&local_store)
                .map(|c| seen_stores.insert(c))
                .unwrap_or(true)
            && let Ok(store_dir) = MountedDynaDir::open(&local_store)
        {
            mounted_stores.push(store_dir);
        }
    }
    for sys_store in default_system_store_dirs() {
        if fs::canonicalize(&sys_store)
            .map(|c| seen_stores.insert(c))
            .unwrap_or(true)
            && let Ok(store_dir) = MountedDynaDir::open(&sys_store)
        {
            mounted_stores.push(store_dir);
        }
    }
    Ok((mounted, mounted_dyna, mounted_stores))
}
