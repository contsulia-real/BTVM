use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::core::H;
use crate::gui::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, MemoryDisplay, ResizeDir, TextMetrics,
    TextureUpload, WindowConfig,
};
use crate::net::{NetCtlResult, PollEntry, QuicCtlResult, is_ip_literal};
use crate::perm::{
    MemoryPermissionStore, PermissionEnforcer, PermissionGrant, PermissionKind, PermissionManifest,
    PermissionRequest, ProgramIdentity,
};
use crate::pkg_meta::DynaNeed;

use super::{
    ClockId, Host, IoOpOutcome, OpenFlags, SeekWhence, Stat, SysError, Timestamp, normalized_key,
    pick_best_dyna_candidate,
};

mod fds;
mod gui;
mod net;
mod net_ops;
#[cfg(test)]
mod net_tests;
mod quic;
mod setup;

use net::MemoryNet;
use quic::MemoryQuic;

#[derive(Clone, Debug)]
struct MemDir {
    read_only: bool,
    files: BTreeMap<String, Vec<u8>>,
    /// Optional synthetic file sizes for testing `SYS_STAT`/`SYS_SEEK` `EOVERFLOW`.
    synthetic_sizes: BTreeMap<String, u64>,
}

#[derive(Clone, Debug)]
struct MemPipe {
    buf: VecDeque<u8>,
    closed_write: bool,
    blocking: bool,
    read_timeout_ms: Option<i64>,
}

type PermCallback = Box<dyn FnMut(&PermissionRequest<'_>) -> PermissionGrant + Send>;

#[derive(Clone)]
struct PermHandler(Arc<Mutex<PermCallback>>);

impl fmt::Debug for PermHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PermHandler(..)")
    }
}

#[derive(Clone, Debug)]
pub(super) enum MemFd {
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
    PipeRead {
        pipe_id: usize,
    },
    PipeWrite {
        pipe_id: usize,
    },
    TcpListener {
        id: usize,
    },
    TcpStream {
        end_id: usize,
    },
    UdpSocket {
        id: usize,
    },
    QuicListener {
        id: usize,
    },
    QuicConn {
        end_id: usize,
    },
    QuicStream {
        end_id: usize,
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
    perm_enforcer: PermissionEnforcer,
    perm_store: Arc<Mutex<MemoryPermissionStore>>,
    perm_handler: PermHandler,
    session_in_use: bool,
    prompt_count: usize,
    last_prompt: Option<String>,
    last_scope: Option<String>,
    manifest_dir_id: Option<usize>,
    pipes: BTreeMap<usize, MemPipe>,
    next_pipe_id: usize,
    poll_clock_step_ns: i128,
    display: MemoryDisplay,
    net: MemoryNet,
    quic: MemoryQuic,
    cli_net_manifest: PermissionManifest,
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
            perm_enforcer: PermissionEnforcer::new(false, true),
            perm_store: Arc::new(Mutex::new(MemoryPermissionStore::new())),
            perm_handler: PermHandler(Arc::new(Mutex::new(Box::new(|_| PermissionGrant::Deny)))),
            session_in_use: true,
            prompt_count: 0,
            last_prompt: None,
            last_scope: None,
            manifest_dir_id: None,
            pipes: BTreeMap::new(),
            next_pipe_id: 0,
            poll_clock_step_ns: 0,
            display: MemoryDisplay::new(),
            net: MemoryNet::new(),
            quic: MemoryQuic::new(),
            cli_net_manifest: PermissionManifest::default(),
        }
    }

    fn authorize_net(&mut self, kind: PermissionKind, target: &str) -> Result<(), SysError> {
        if self.cli_net_manifest.allows(kind, target) {
            return Ok(());
        }
        self.authorize(kind, target)
    }

    fn authorize_net_connect(&mut self, host: &str, canon_target: &str) -> Result<(), SysError> {
        if !is_ip_literal(host) {
            self.authorize_net(PermissionKind::NetDns, host)?;
        }
        self.authorize_net(PermissionKind::NetConnect, canon_target)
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
        self.read_fd(fd, buf)
    }

    fn write(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        self.write_fd(fd, buf)
    }

    fn open(&mut self, dir_id: i64, path: &str, flags: OpenFlags) -> Result<i64, SysError> {
        self.open_fd(dir_id, path, flags)
    }

    fn close(&mut self, fd: i64) -> Result<(), SysError> {
        self.close_fd(fd)
    }

    fn seek(&mut self, fd: i64, offset: i64, whence: SeekWhence) -> Result<i64, SysError> {
        self.seek_fd(fd, offset, whence)
    }

    fn stat(&mut self, fd: i64) -> Result<Stat, SysError> {
        self.stat_fd(fd)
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

    fn set_program_identity(&mut self, identity: Option<ProgramIdentity>) {
        self.perm_enforcer.set_identity(identity);
    }

    fn is_session_in_use(&self) -> bool {
        self.session_in_use && self.display.any_window_focused_or_no_windows()
    }

    fn request_permission(&mut self, req: &PermissionRequest<'_>) -> PermissionGrant {
        self.prompt_count += 1;
        self.last_prompt = Some(req.format_objective_prompt());
        self.last_scope = Some(req.display_scope());
        let mut handler = self.perm_handler.0.lock().unwrap();
        handler(req)
    }

    fn authorize(&mut self, kind: PermissionKind, target: &str) -> Result<(), SysError> {
        let in_use = self.is_session_in_use();
        let store_arc = Arc::clone(&self.perm_store);
        let mut store = store_arc.lock().unwrap();
        let prompt_count = &mut self.prompt_count;
        let last_prompt = &mut self.last_prompt;
        let last_scope = &mut self.last_scope;
        let handler_arc = Arc::clone(&self.perm_handler.0);
        self.perm_enforcer
            .authorize(kind, target, in_use, Some(&mut *store), |req| {
                *prompt_count += 1;
                *last_prompt = Some(req.format_objective_prompt());
                *last_scope = Some(req.display_scope());
                let mut handler = handler_arc.lock().unwrap();
                handler(req)
            })
    }

    fn read_cooperative(&mut self, fd: i64, buf: &mut [u8]) -> IoOpOutcome<usize> {
        self.read_cooperative_fd(fd, buf)
    }

    fn write_cooperative(&mut self, fd: i64, buf: &[u8]) -> IoOpOutcome<usize> {
        self.write_cooperative_fd(fd, buf)
    }

    fn poll_waiters(&mut self, _timeout_ms: u64) -> bool {
        if self.poll_clock_step_ns != 0 {
            self.monotonic.1 += self.poll_clock_step_ns;
        }
        self.net.take_progress()
            || self.quic.take_progress()
            || self.display.has_pending_events()
            || self.fds.values().any(|fd| {
                if let MemFd::PipeRead { pipe_id } = fd
                    && let Some(pipe) = self.pipes.get(pipe_id)
                {
                    !pipe.buf.is_empty() || pipe.closed_write
                } else {
                    false
                }
            })
    }

    fn net_tcp_listen(
        &mut self,
        addr: &str,
        _backlog: i64,
        _flags: i64,
    ) -> Result<(i64, u16), SysError> {
        self.net_tcp_listen_impl(addr)
    }

    fn net_tcp_accept(&mut self, listener_fd: i64, timeout_ms: i64) -> IoOpOutcome<(i64, String)> {
        self.net_tcp_accept_impl(listener_fd, timeout_ms)
    }

    fn net_tcp_connect(
        &mut self,
        _controller_idx: usize,
        addr: &str,
        _timeout_ms: i64,
        _flags: i64,
    ) -> IoOpOutcome<i64> {
        self.net_tcp_connect_impl(addr)
    }

    fn net_udp_bind(&mut self, addr: &str, _flags: i64) -> Result<(i64, u16), SysError> {
        self.net_udp_bind_impl(addr)
    }

    fn net_udp_sendto(
        &mut self,
        fd: i64,
        addr: &str,
        data: &[u8],
        _flags: i64,
    ) -> Result<usize, SysError> {
        self.net_udp_sendto_impl(fd, addr, data)
    }

    fn net_udp_recvfrom(
        &mut self,
        fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
        self.net_udp_recvfrom_impl(fd, buf, timeout_ms)
    }

    fn net_ctl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
        _arg1: i64,
    ) -> Result<NetCtlResult, SysError> {
        self.net_ctl_impl(fd, cmd, arg0)
    }

    fn net_poll(&mut self, entries: &mut [PollEntry], timeout_ms: i64) -> IoOpOutcome<usize> {
        self.net_poll_impl(entries, timeout_ms)
    }

    fn net_resolve(&mut self, host: &str) -> Result<Vec<String>, SysError> {
        self.net_resolve_impl(host)
    }

    fn net_tls_upgrade(&mut self, fd: i64, server_name: &str) -> IoOpOutcome<()> {
        self.net_tls_upgrade_impl(fd, server_name)
    }

    fn net_udp_connect(&mut self, fd: i64, addr: &str) -> Result<(), SysError> {
        self.net_udp_connect_impl(fd, addr)
    }

    fn net_quic_connect(
        &mut self,
        _controller_idx: usize,
        addr: &str,
        sni: &str,
        alpn: &str,
        _timeout_ms: i64,
        _flags: i64,
    ) -> IoOpOutcome<i64> {
        self.net_quic_connect_impl(addr, sni, alpn)
    }

    fn net_quic_listen(
        &mut self,
        addr: &str,
        _cert_der: &[u8],
        _key_der: &[u8],
        alpn: &str,
        _flags: i64,
    ) -> Result<(i64, u16), SysError> {
        self.net_quic_listen_impl(addr, alpn)
    }

    fn net_quic_accept(&mut self, listener_fd: i64, timeout_ms: i64) -> IoOpOutcome<(i64, String)> {
        self.net_quic_accept_impl(listener_fd, timeout_ms)
    }

    fn net_quic_open_stream(&mut self, conn_fd: i64, is_bidi: bool) -> Result<i64, SysError> {
        self.net_quic_open_stream_impl(conn_fd, is_bidi)
    }

    fn net_quic_accept_stream(
        &mut self,
        conn_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, bool)> {
        self.net_quic_accept_stream_impl(conn_fd, timeout_ms)
    }

    fn net_quic_send_datagram(&mut self, conn_fd: i64, data: &[u8]) -> Result<usize, SysError> {
        self.net_quic_send_datagram_impl(conn_fd, data)
    }

    fn net_quic_recv_datagram(
        &mut self,
        conn_fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        self.net_quic_recv_datagram_impl(conn_fd, buf, timeout_ms)
    }

    fn net_quic_ctl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
        _arg1: i64,
    ) -> Result<QuicCtlResult, SysError> {
        self.net_quic_ctl_impl(fd, cmd, arg0)
    }

    fn gui_open_window(&mut self, cfg: &WindowConfig) -> Result<i64, SysError> {
        self.gui_open_window_impl(cfg)
    }

    fn gui_close_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.display.close_window(win_id)
    }

    fn gui_poll_events(
        &mut self,
        win_id: i64,
        max_events: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        self.display.poll_events(win_id, max_events, timeout_ms)
    }

    fn gui_submit(&mut self, win_id: i64, cmds: Vec<DrawCmd>, flags: i64) -> Result<i64, SysError> {
        self.display.submit(win_id, cmds, flags)
    }

    fn gui_texture_upload(&mut self, win_id: i64, upload: TextureUpload) -> Result<i64, SysError> {
        self.display.texture_upload(win_id, upload)
    }

    fn gui_texture_free(&mut self, win_id: i64, tex_id: i64) -> Result<(), SysError> {
        self.display.texture_free(win_id, tex_id)
    }

    fn gui_measure_text(
        &mut self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, SysError> {
        self.display.measure_text(win_id, text, size_px, style)
    }

    fn gui_get_size(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.display.get_size(win_id)
    }

    fn gui_get_scale_and_focus(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.display.get_scale_and_focus(win_id)
    }

    fn gui_set_title(&mut self, win_id: i64, title: &str) -> Result<(), SysError> {
        self.display.set_title(win_id, title)
    }

    fn gui_set_cursor(&mut self, win_id: i64, cursor: CursorKind) -> Result<(), SysError> {
        self.display.set_cursor(win_id, cursor)
    }

    fn gui_set_fullscreen(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.gui_set_fullscreen_impl(win_id, enable)
    }

    fn gui_clipboard_get(&mut self, win_id: i64) -> Result<String, SysError> {
        self.gui_clipboard_get_impl(win_id)
    }

    fn gui_clipboard_set(&mut self, win_id: i64, text: &str) -> Result<(), SysError> {
        self.gui_clipboard_set_impl(win_id, text)
    }

    fn gui_drag_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.display.drag_window(win_id)
    }

    fn gui_drag_resize(&mut self, win_id: i64, dir: ResizeDir) -> Result<(), SysError> {
        self.display.drag_resize(win_id, dir)
    }

    fn gui_set_minimized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.display.set_minimized(win_id, enable)
    }

    fn gui_set_maximized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.display.set_maximized(win_id, enable)
    }

    fn gui_get_window_state(&self, win_id: i64) -> Result<i64, SysError> {
        self.display.get_window_state(win_id)
    }

    fn gui_set_min_size(&mut self, win_id: i64, min_w: u32, min_h: u32) -> Result<(), SysError> {
        self.display.set_min_size(win_id, min_w, min_h)
    }

    fn gui_set_max_size(&mut self, win_id: i64, max_w: u32, max_h: u32) -> Result<(), SysError> {
        self.display.set_max_size(win_id, max_w, max_h)
    }

    fn gui_set_backdrop(
        &mut self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), SysError> {
        self.display.set_backdrop(win_id, mode, corner_radius)
    }

    fn gui_set_ime_cursor(&mut self, win_id: i64, x: i64, y: i64) -> Result<(), SysError> {
        self.display.set_ime_cursor(win_id, x, y)
    }
}
