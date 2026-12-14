use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::dyna::DynaImage;
use crate::gui::MemoryDisplay;
use crate::host::{SysError, normalized_key};
use crate::perm::{MemoryPermissionStore, PermissionGrant, PermissionManifest, PermissionRequest};

use super::{MemDir, MemFd, MemPipe, MemoryHost, PermHandler};

impl MemoryHost {
    pub fn display(&self) -> &MemoryDisplay {
        &self.display
    }

    pub fn display_mut(&mut self) -> &mut MemoryDisplay {
        &mut self.display
    }

    pub fn with_shared_perm_store(mut self, store: Arc<Mutex<MemoryPermissionStore>>) -> Self {
        self.perm_store = store;
        self
    }

    pub fn set_sandbox_only(&mut self, sandbox_only: bool) {
        self.perm_enforcer.sandbox_only = sandbox_only;
    }

    pub fn set_interactive(&mut self, interactive: bool) {
        self.perm_enforcer.interactive = interactive;
    }

    pub fn set_session_in_use(&mut self, in_use: bool) {
        self.session_in_use = in_use;
    }

    pub fn set_permission_handler(
        &mut self,
        handler: impl FnMut(&PermissionRequest<'_>) -> PermissionGrant + Send + 'static,
    ) {
        self.perm_handler = PermHandler(Arc::new(Mutex::new(Box::new(handler))));
    }

    pub fn permission_prompt_count(&self) -> usize {
        self.prompt_count
    }

    pub fn last_permission_prompt(&self) -> Option<&str> {
        self.last_prompt.as_deref()
    }

    pub fn last_permission_scope(&self) -> Option<&str> {
        self.last_scope.as_deref()
    }

    pub fn allow_net_rules(&mut self, raw_rules: Vec<String>) -> Result<(), String> {
        self.cli_net_manifest = PermissionManifest::new(raw_rules)?;
        Ok(())
    }

    pub fn add_dns_record(&mut self, host: &str, ips: Vec<String>) {
        self.net.add_dns_record(host, ips);
    }

    pub fn reject_tls_sni(&mut self, sni: &str) {
        self.net.reject_tls_sni(sni);
    }

    pub fn set_tcp_max_read_chunk(&mut self, max_chunk: Option<usize>) {
        self.net.set_tcp_max_read_chunk(max_chunk);
    }

    pub fn mount_manifest_fs_root(&mut self, read_only: bool) -> i64 {
        let id = self.mount_dir(read_only);
        self.manifest_dir_id = Some(id as usize);
        id
    }

    pub fn insert_manifest_file(
        &mut self,
        path: &str,
        data: impl Into<Vec<u8>>,
    ) -> Result<(), SysError> {
        let dir_id = match self.manifest_dir_id {
            Some(id) => id as i64,
            None => self.mount_manifest_fs_root(false),
        };
        self.insert_file(dir_id, path, data)
    }

    pub fn mount_pipe(&mut self, blocking: bool, read_timeout_ms: Option<i64>) -> (i64, i64) {
        let pipe_id = self.next_pipe_id;
        self.next_pipe_id += 1;
        self.pipes.insert(
            pipe_id,
            MemPipe {
                buf: VecDeque::new(),
                closed_write: false,
                blocking,
                read_timeout_ms,
            },
        );
        let read_fd = self.alloc_fd();
        self.fds.insert(read_fd, MemFd::PipeRead { pipe_id });
        let write_fd = self.alloc_fd();
        self.fds.insert(write_fd, MemFd::PipeWrite { pipe_id });
        (read_fd, write_fd)
    }

    pub fn pipe_write_host(&mut self, write_fd: i64, data: &[u8]) -> Result<usize, SysError> {
        crate::host::Host::write(self, write_fd, data)
    }

    pub fn pipe_close_write_host(&mut self, write_fd: i64) -> Result<(), SysError> {
        let Some(&MemFd::PipeWrite { pipe_id }) = self.fds.get(&write_fd) else {
            return Err(SysError::Ebadf);
        };
        if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
            pipe.closed_write = true;
        }
        self.fds.remove(&write_fd);
        Ok(())
    }

    pub fn set_poll_clock_step_ns(&mut self, step_ns: i128) {
        self.poll_clock_step_ns = step_ns;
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
}
