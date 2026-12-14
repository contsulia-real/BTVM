use std::collections::BTreeMap;
#[cfg(feature = "quic")]
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use super::{ClockId, Host, IoOpOutcome, OpenFlags, SeekWhence, Stat, SysError, Timestamp};
use crate::gui::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, ResizeDir, TextMetrics, TextureUpload,
    WindowConfig,
};
use crate::net::{NetCtlResult, PollEntry, QuicCtlResult};
use crate::perm::store::FilePermissionStore;
use crate::perm::{
    PermissionEnforcer, PermissionGrant, PermissionKind, PermissionManifest, PermissionRequest,
    ProgramIdentity,
};
use crate::pkg_meta::DynaNeed;

mod dyna;
mod fds;
#[cfg(feature = "gui")]
mod gui;
mod net;
mod net_ctl;
mod quic;
#[cfg(feature = "tls")]
mod tls;

pub use dyna::MountedDynaDir;
use fds::StdFd;
use net::StdNetState;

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

/// Capability-sandboxed host backed by `cap-std = "4.0.3"`.
pub struct StdHost {
    dirs: Vec<MountedDir>,
    dyna_dirs: Vec<MountedDynaDir>,
    dyna_stores: Vec<MountedDynaDir>,
    fds: BTreeMap<i64, StdFd>,
    args: Vec<String>,
    start: Instant,
    perm_enforcer: PermissionEnforcer,
    perm_store: Option<FilePermissionStore>,
    session_in_use: bool,
    manifest_fs_root: Option<Dir>,
    net: StdNetState,
    #[cfg(feature = "tls")]
    tls_config: btvm_tls::TlsClientConfig,
    #[cfg(feature = "quic")]
    quic_config: btvm_quic::QuicClientConfig,
    #[cfg(feature = "quic")]
    quic: btvm_quic::QuicRuntime,
    #[cfg(feature = "quic")]
    pending_quic_connects: HashMap<usize, (String, usize)>,
    #[cfg(feature = "gui")]
    gui: Option<super::GuiBridge>,
    #[cfg(feature = "gui")]
    pending_window_auth: Option<super::gui_host::PendingWindowAuth>,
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
            perm_enforcer: PermissionEnforcer::new(false, false),
            perm_store: None,
            session_in_use: true,
            manifest_fs_root: None,
            net: StdNetState::new(),
            #[cfg(feature = "tls")]
            tls_config: btvm_tls::TlsClientConfig::default_shared(),
            #[cfg(feature = "quic")]
            quic_config: btvm_quic::QuicClientConfig::default_shared(),
            #[cfg(feature = "quic")]
            quic: btvm_quic::QuicRuntime::new(),
            #[cfg(feature = "quic")]
            pending_quic_connects: HashMap::new(),
            #[cfg(feature = "gui")]
            gui: None,
            #[cfg(feature = "gui")]
            pending_window_auth: None,
        }
    }

    #[cfg(feature = "gui")]
    pub fn with_gui(mut self, gui: super::GuiBridge) -> Self {
        self.gui = Some(gui);
        self
    }

    #[cfg(feature = "tls")]
    pub fn with_extra_tls_root_ders(
        mut self,
        extra_ders: &[Vec<u8>],
    ) -> Result<Self, btvm_tls::TlsError> {
        self.tls_config = btvm_tls::TlsClientConfig::with_extra_root_ders(extra_ders)?;
        #[cfg(feature = "quic")]
        {
            self.quic_config = btvm_quic::QuicClientConfig::with_extra_root_ders(extra_ders)
                .map_err(|err| btvm_tls::TlsError::InvalidCertificate(err.to_string()))?;
        }
        Ok(self)
    }

    #[cfg(feature = "quic")]
    pub fn with_extra_quic_root_ders(
        mut self,
        extra_ders: &[Vec<u8>],
    ) -> Result<Self, btvm_quic::QuicError> {
        self.quic_config = btvm_quic::QuicClientConfig::with_extra_root_ders(extra_ders)?;
        Ok(self)
    }

    pub fn with_sandbox_only(mut self, sandbox_only: bool) -> Self {
        self.perm_enforcer.sandbox_only = sandbox_only;
        self
    }

    pub fn with_cli_net_permissions(mut self, manifest: PermissionManifest) -> Self {
        self.net.cli_net_manifest = manifest;
        self
    }

    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.perm_enforcer.interactive = interactive;
        self
    }

    pub fn with_permission_store(mut self, store: FilePermissionStore) -> Self {
        self.perm_store = Some(store);
        self
    }

    pub fn with_default_permission_store(mut self) -> Self {
        self.perm_store = FilePermissionStore::open_default().ok();
        self
    }

    pub fn set_manifest_fs_root(&mut self, root: &Path) -> io::Result<()> {
        let dir = Dir::open_ambient_dir(root, ambient_authority())?;
        self.manifest_fs_root = Some(dir);
        Ok(())
    }

    pub fn with_manifest_fs_root(mut self, root: &Path) -> io::Result<Self> {
        self.set_manifest_fs_root(root)?;
        Ok(self)
    }

    pub fn set_session_in_use(&mut self, in_use: bool) {
        self.session_in_use = in_use;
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

    fn has_net_fds(&self) -> bool {
        self.fds.values().any(|f| {
            matches!(
                f,
                StdFd::TcpListener(_)
                    | StdFd::TcpStream(_)
                    | StdFd::UdpSocket(_)
                    | StdFd::QuicListener { .. }
                    | StdFd::QuicConn { .. }
                    | StdFd::QuicStream { .. }
            )
        })
    }

    fn authorize_net(&mut self, kind: PermissionKind, target: &str) -> Result<(), SysError> {
        if self.net.cli_net_manifest.allows(kind, target) {
            return Ok(());
        }
        self.authorize(kind, target)
    }

    fn authorize_net_connect(&mut self, host: &str, canon_target: &str) -> Result<(), SysError> {
        if !crate::net::is_ip_literal(host) {
            self.authorize_net(PermissionKind::NetDns, host)?;
        }
        self.authorize_net(PermissionKind::NetConnect, canon_target)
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
        self.load_dyna_impl(dir_id, path)
    }

    fn resolve_dyna_need(&mut self, need: &DynaNeed) -> Result<(String, Vec<u8>), SysError> {
        self.resolve_dyna_need_impl(need)
    }

    fn set_program_identity(&mut self, identity: Option<ProgramIdentity>) {
        self.perm_enforcer.set_identity(identity);
    }

    fn is_session_in_use(&self) -> bool {
        #[cfg(feature = "gui")]
        if let Some(gui) = &self.gui {
            return self.session_in_use && gui.is_session_in_use();
        }
        self.session_in_use
    }

    fn request_permission(&mut self, req: &PermissionRequest<'_>) -> PermissionGrant {
        if !self.perm_enforcer.interactive || self.perm_enforcer.sandbox_only {
            return PermissionGrant::Deny;
        }
        #[cfg(feature = "gui")]
        if let Some(gui) = &self.gui {
            return gui.request_trusted_permission(req);
        }
        prompt_terminal_permission(req)
    }

    fn authorize(&mut self, kind: PermissionKind, target: &str) -> Result<(), SysError> {
        let in_use = self.is_session_in_use();
        #[cfg(feature = "gui")]
        let gui_ref = self.gui.as_ref();
        self.perm_enforcer
            .authorize(kind, target, in_use, self.perm_store.as_mut(), |req| {
                #[cfg(feature = "gui")]
                if let Some(gui) = gui_ref {
                    return gui.request_trusted_permission(req);
                }
                prompt_terminal_permission(req)
            })
    }

    fn read_cooperative(&mut self, fd: i64, buf: &mut [u8]) -> IoOpOutcome<usize> {
        self.read_cooperative_fd(fd, buf)
    }

    fn write_cooperative(&mut self, fd: i64, buf: &[u8]) -> IoOpOutcome<usize> {
        self.write_cooperative_fd(fd, buf)
    }

    fn cancel_pending_io(&mut self, controller_idx: usize) {
        self.net.cancel_controller(controller_idx);
        self.cancel_quic_controller(controller_idx);
    }

    fn poll_waiters(&mut self, timeout_ms: u64) -> bool {
        let quic_prog = self.drive_quic();
        let net_active =
            self.has_net_fds() || self.net.has_pending_connects() || self.has_quic_active();
        if self.net.take_progress() || quic_prog {
            return true;
        }
        #[cfg(feature = "gui")]
        if let Some(gui) = &self.gui {
            let capped = if net_active {
                timeout_ms.min(2)
            } else {
                timeout_ms
            };
            return gui.wait_for_events(capped) || net_active;
        }
        if timeout_ms > 0 {
            std::thread::sleep(Duration::from_millis(timeout_ms.min(2)));
        }
        net_active
    }

    fn has_external_event_source(&self) -> bool {
        let net_active =
            self.has_net_fds() || self.net.has_pending_connects() || self.has_quic_active();
        #[cfg(feature = "gui")]
        {
            self.gui.is_some() || net_active
        }
        #[cfg(not(feature = "gui"))]
        {
            net_active
        }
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
        controller_idx: usize,
        addr: &str,
        timeout_ms: i64,
        _flags: i64,
    ) -> IoOpOutcome<i64> {
        self.net_tcp_connect_impl(controller_idx, addr, timeout_ms)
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
        controller_idx: usize,
        addr: &str,
        sni: &str,
        alpn: &str,
        timeout_ms: i64,
        _flags: i64,
    ) -> IoOpOutcome<i64> {
        self.net_quic_connect_impl(controller_idx, addr, sni, alpn, timeout_ms)
    }

    fn net_quic_listen(
        &mut self,
        addr: &str,
        cert_der: &[u8],
        key_der: &[u8],
        alpn: &str,
        _flags: i64,
    ) -> Result<(i64, u16), SysError> {
        self.net_quic_listen_impl(addr, cert_der, key_der, alpn)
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

    #[cfg(feature = "gui")]
    fn gui_open_window(&mut self, cfg: &WindowConfig) -> Result<i64, SysError> {
        self.gui_open_window_impl(cfg)
    }

    #[cfg(feature = "gui")]
    fn gui_close_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.gui_close_window_impl(win_id)
    }

    #[cfg(feature = "gui")]
    fn gui_poll_events(
        &mut self,
        win_id: i64,
        max_events: usize,
        timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        self.gui_poll_events_impl(win_id, max_events, timeout_ms)
    }

    #[cfg(feature = "gui")]
    fn gui_submit(
        &mut self,
        win_id: i64,
        cmds: Vec<DrawCmd>,
        _flags: i64,
    ) -> Result<i64, SysError> {
        self.gui_submit_impl(win_id, cmds)
    }

    #[cfg(feature = "gui")]
    fn gui_texture_upload(&mut self, win_id: i64, upload: TextureUpload) -> Result<i64, SysError> {
        self.gui_texture_upload_impl(win_id, upload)
    }

    #[cfg(feature = "gui")]
    fn gui_texture_free(&mut self, win_id: i64, tex_id: i64) -> Result<(), SysError> {
        self.gui_texture_free_impl(win_id, tex_id)
    }

    #[cfg(feature = "gui")]
    fn gui_measure_text(
        &mut self,
        win_id: i64,
        text: &str,
        size_px: u32,
        style: u32,
    ) -> Result<TextMetrics, SysError> {
        self.gui_measure_text_impl(win_id, text, size_px, style)
    }

    #[cfg(feature = "gui")]
    fn gui_get_size(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.gui_get_size_impl(win_id)
    }

    #[cfg(feature = "gui")]
    fn gui_get_scale_and_focus(&self, win_id: i64) -> Result<(i64, i64), SysError> {
        self.gui_get_scale_and_focus_impl(win_id)
    }

    #[cfg(feature = "gui")]
    fn gui_set_title(&mut self, win_id: i64, title: &str) -> Result<(), SysError> {
        self.gui_set_title_impl(win_id, title)
    }

    #[cfg(feature = "gui")]
    fn gui_set_cursor(&mut self, win_id: i64, cursor: CursorKind) -> Result<(), SysError> {
        self.gui_set_cursor_impl(win_id, cursor)
    }

    #[cfg(feature = "gui")]
    fn gui_set_fullscreen(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.gui_set_fullscreen_impl(win_id, enable)
    }

    #[cfg(feature = "gui")]
    fn gui_clipboard_get(&mut self, win_id: i64) -> Result<String, SysError> {
        self.gui_clipboard_get_impl(win_id)
    }

    #[cfg(feature = "gui")]
    fn gui_clipboard_set(&mut self, win_id: i64, text: &str) -> Result<(), SysError> {
        self.gui_clipboard_set_impl(win_id, text)
    }

    #[cfg(feature = "gui")]
    fn gui_drag_window(&mut self, win_id: i64) -> Result<(), SysError> {
        self.gui_drag_window_impl(win_id)
    }

    #[cfg(feature = "gui")]
    fn gui_drag_resize(&mut self, win_id: i64, dir: ResizeDir) -> Result<(), SysError> {
        self.gui_drag_resize_impl(win_id, dir)
    }

    #[cfg(feature = "gui")]
    fn gui_set_minimized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.gui_set_minimized_impl(win_id, enable)
    }

    #[cfg(feature = "gui")]
    fn gui_set_maximized(&mut self, win_id: i64, enable: bool) -> Result<(), SysError> {
        self.gui_set_maximized_impl(win_id, enable)
    }

    #[cfg(feature = "gui")]
    fn gui_get_window_state(&self, win_id: i64) -> Result<i64, SysError> {
        self.gui_get_window_state_impl(win_id)
    }

    #[cfg(feature = "gui")]
    fn gui_set_min_size(&mut self, win_id: i64, min_w: u32, min_h: u32) -> Result<(), SysError> {
        self.gui_set_min_size_impl(win_id, min_w, min_h)
    }

    #[cfg(feature = "gui")]
    fn gui_set_max_size(&mut self, win_id: i64, max_w: u32, max_h: u32) -> Result<(), SysError> {
        self.gui_set_max_size_impl(win_id, max_w, max_h)
    }

    #[cfg(feature = "gui")]
    fn gui_set_backdrop(
        &mut self,
        win_id: i64,
        mode: BackdropMode,
        corner_radius: u32,
    ) -> Result<(), SysError> {
        self.gui_set_backdrop_impl(win_id, mode, corner_radius)
    }

    #[cfg(feature = "gui")]
    fn gui_set_ime_cursor(&mut self, win_id: i64, x: i64, y: i64) -> Result<(), SysError> {
        self.gui_set_ime_cursor_impl(win_id, x, y)
    }
}

fn prompt_terminal_permission(req: &PermissionRequest<'_>) -> PermissionGrant {
    let mut stderr = io::stderr();
    let _ = stderr.write_all(req.format_objective_prompt().as_bytes());
    let _ = stderr.flush();
    let mut line = String::new();
    let stdin = io::stdin();
    let mut locked = stdin.lock();
    if locked.read_line(&mut line).is_err() {
        return PermissionGrant::Deny;
    }
    match line.trim() {
        "1" => PermissionGrant::Always,
        "2" => PermissionGrant::WhileInUse,
        "3" => PermissionGrant::Once,
        _ => PermissionGrant::Deny,
    }
}
