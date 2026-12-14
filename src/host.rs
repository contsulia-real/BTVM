//! Host capability interface, deterministic in-memory host, and sandboxed OS host.

use std::fmt;
use std::path::PathBuf;

use crate::core::H;
use crate::dyna::DynaImage;
use crate::gui::{
    BackdropMode, CursorKind, DrawCmd, GuiEvent, ResizeDir, TextMetrics, TextureUpload,
    WindowConfig,
};
use crate::net::{NetCtlResult, PollEntry, QuicCtlResult};
use crate::perm::{PermissionGrant, PermissionKind, PermissionRequest, ProgramIdentity};
use crate::pkg_meta::{DynaNeed, VersionReq};

/// Standard P2 / P2-C syscall error codes written to `D_resp.status`.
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
    Eagain = -12,
    Etimedout = -13,
    Econnrefused = -14,
    Econnreset = -15,
    Eaddrinuse = -16,
    Enotconn = -17,
    Etls = -18,
}

/// Outcome of a potentially cooperative-blocking host I/O operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IoOpOutcome<T> {
    Ready(Result<T, SysError>),
    WouldBlock { timeout_ms: Option<i64> },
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

pub(crate) fn normalized_key(path: &str) -> Result<String, SysError> {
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

    /// Loads raw `.dyna` bytes from an authorized `--dyna-dir` mount, returning `(canonical_key, bytes)`.
    fn load_dyna(&mut self, _dir_id: i64, _path: &str) -> Result<(String, Vec<u8>), SysError> {
        Err(SysError::Eacces)
    }

    /// Resolves a declarative TEF/DYNA dynamic library dependency by `(name, version_req, preferred_hash)`.
    fn resolve_dyna_need(&mut self, _need: &DynaNeed) -> Result<(String, Vec<u8>), SysError> {
        Err(SysError::Enoent)
    }

    /// Attaches the verified identity and permission manifest of the loaded guest program.
    fn set_program_identity(&mut self, _identity: Option<ProgramIdentity>) {}

    /// Returns whether the host session is currently active/focused (governs `WhileInUse` grants).
    fn is_session_in_use(&self) -> bool {
        true
    }

    /// Prompts the user/host policy for an objective permission request (never contains guest prose).
    fn request_permission(&mut self, _req: &PermissionRequest<'_>) -> PermissionGrant {
        PermissionGrant::Deny
    }

    /// Runs 3-stage manifest + session/store + JIT elevation authorization for `(kind, target)`.
    fn authorize(&mut self, _kind: PermissionKind, _target: &str) -> Result<(), SysError> {
        Err(SysError::Eacces)
    }

    /// Reads bytes cooperatively, returning `WouldBlock` when a blocking stream has no data yet.
    fn read_cooperative(&mut self, fd: i64, buf: &mut [u8]) -> IoOpOutcome<usize> {
        IoOpOutcome::Ready(self.read(fd, buf))
    }

    /// Writes bytes cooperatively, returning `WouldBlock` when a blocking stream cannot accept bytes yet.
    fn write_cooperative(&mut self, fd: i64, buf: &[u8]) -> IoOpOutcome<usize> {
        IoOpOutcome::Ready(self.write(fd, buf))
    }

    /// Cancels any host-side pending I/O state associated with `controller_idx` (e.g., on timeout/exit).
    fn cancel_pending_io(&mut self, _controller_idx: usize) {}

    /// Polls pending host I/O or event waiters; returns `true` if any waiter may now make progress.
    fn poll_waiters(&mut self, _timeout_ms: u64) -> bool {
        false
    }

    /// Returns `true` when external host threads/UI/sockets may wake blocked `WaitingIo` controllers.
    fn has_external_event_source(&self) -> bool {
        false
    }

    fn net_tcp_listen(
        &mut self,
        _addr: &str,
        _backlog: i64,
        _flags: i64,
    ) -> Result<(i64, u16), SysError> {
        Err(SysError::Enosys)
    }

    fn net_tcp_accept(
        &mut self,
        _listener_fd: i64,
        _timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_tcp_connect(
        &mut self,
        _controller_idx: usize,
        _addr: &str,
        _timeout_ms: i64,
        _flags: i64,
    ) -> IoOpOutcome<i64> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_udp_bind(&mut self, _addr: &str, _flags: i64) -> Result<(i64, u16), SysError> {
        Err(SysError::Enosys)
    }

    fn net_udp_sendto(
        &mut self,
        _fd: i64,
        _addr: &str,
        _data: &[u8],
        _flags: i64,
    ) -> Result<usize, SysError> {
        Err(SysError::Enosys)
    }

    fn net_udp_recvfrom(
        &mut self,
        _fd: i64,
        _buf: &mut [u8],
        _timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_ctl(
        &mut self,
        _fd: i64,
        _cmd: i64,
        _arg0: i64,
        _arg1: i64,
    ) -> Result<NetCtlResult, SysError> {
        Err(SysError::Enosys)
    }

    fn net_tls_upgrade(&mut self, _fd: i64, _server_name: &str) -> IoOpOutcome<()> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_poll(&mut self, _entries: &mut [PollEntry], _timeout_ms: i64) -> IoOpOutcome<usize> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_resolve(&mut self, _host: &str) -> Result<Vec<String>, SysError> {
        Err(SysError::Enosys)
    }

    fn net_udp_connect(&mut self, _fd: i64, _addr: &str) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn net_quic_connect(
        &mut self,
        _controller_idx: usize,
        _addr: &str,
        _sni: &str,
        _alpn: &str,
        _timeout_ms: i64,
        _flags: i64,
    ) -> IoOpOutcome<i64> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_quic_listen(
        &mut self,
        _addr: &str,
        _cert_der: &[u8],
        _key_der: &[u8],
        _alpn: &str,
        _flags: i64,
    ) -> Result<(i64, u16), SysError> {
        Err(SysError::Enosys)
    }

    fn net_quic_accept(
        &mut self,
        _listener_fd: i64,
        _timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_quic_open_stream(&mut self, _conn_fd: i64, _is_bidi: bool) -> Result<i64, SysError> {
        Err(SysError::Enosys)
    }

    fn net_quic_accept_stream(
        &mut self,
        _conn_fd: i64,
        _timeout_ms: i64,
    ) -> IoOpOutcome<(i64, bool)> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_quic_send_datagram(&mut self, _conn_fd: i64, _data: &[u8]) -> Result<usize, SysError> {
        Err(SysError::Enosys)
    }

    fn net_quic_recv_datagram(
        &mut self,
        _conn_fd: i64,
        _buf: &mut [u8],
        _timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn net_quic_ctl(
        &mut self,
        _fd: i64,
        _cmd: i64,
        _arg0: i64,
        _arg1: i64,
    ) -> Result<QuicCtlResult, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_open_window(&mut self, _cfg: &WindowConfig) -> Result<i64, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_close_window(&mut self, _win_id: i64) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_poll_events(
        &mut self,
        _win_id: i64,
        _max_events: usize,
        _timeout_ms: i64,
    ) -> IoOpOutcome<(Vec<GuiEvent>, usize)> {
        IoOpOutcome::Ready(Err(SysError::Enosys))
    }

    fn gui_submit(
        &mut self,
        _win_id: i64,
        _cmds: Vec<DrawCmd>,
        _flags: i64,
    ) -> Result<i64, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_texture_upload(
        &mut self,
        _win_id: i64,
        _upload: TextureUpload,
    ) -> Result<i64, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_texture_free(&mut self, _win_id: i64, _tex_id: i64) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_measure_text(
        &mut self,
        _win_id: i64,
        _text: &str,
        _size_px: u32,
        _style: u32,
    ) -> Result<TextMetrics, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_get_size(&self, _win_id: i64) -> Result<(i64, i64), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_get_scale_and_focus(&self, _win_id: i64) -> Result<(i64, i64), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_title(&mut self, _win_id: i64, _title: &str) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_cursor(&mut self, _win_id: i64, _cursor: CursorKind) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_fullscreen(&mut self, _win_id: i64, _enable: bool) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_clipboard_get(&mut self, _win_id: i64) -> Result<String, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_clipboard_set(&mut self, _win_id: i64, _text: &str) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_drag_window(&mut self, _win_id: i64) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_drag_resize(&mut self, _win_id: i64, _dir: ResizeDir) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_minimized(&mut self, _win_id: i64, _enable: bool) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_maximized(&mut self, _win_id: i64, _enable: bool) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_get_window_state(&self, _win_id: i64) -> Result<i64, SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_min_size(&mut self, _win_id: i64, _min_w: u32, _min_h: u32) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_max_size(&mut self, _win_id: i64, _max_w: u32, _max_h: u32) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_backdrop(
        &mut self,
        _win_id: i64,
        _mode: BackdropMode,
        _corner_radius: u32,
    ) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

    fn gui_set_ime_cursor(&mut self, _win_id: i64, _x: i64, _y: i64) -> Result<(), SysError> {
        Err(SysError::Enosys)
    }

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

pub(crate) fn pick_best_dyna_candidate<'a, I>(
    need: &DynaNeed,
    candidates: I,
) -> Result<(String, Vec<u8>), SysError>
where
    I: IntoIterator<Item = (String, &'a [u8])>,
{
    let req = VersionReq::parse(&need.version_req).map_err(|_| SysError::Einval)?;
    let mut best: Option<(crate::pkg_meta::SemVer, bool, String, Vec<u8>)> = None;

    for (key, raw) in candidates {
        let Ok(img) = DynaImage::from_bytes(raw) else {
            continue;
        };
        if img.meta.name != need.name || !req.matches(&img.meta.version) {
            continue;
        }
        let actual_hash = if img.meta.content_hash.is_zero() {
            let Ok(h) = img.compute_content_hash() else {
                continue;
            };
            h
        } else {
            let Ok(computed) = img.compute_content_hash() else {
                continue;
            };
            if computed != img.meta.content_hash {
                continue;
            }
            img.meta.content_hash
        };
        let exact_hash = !need.preferred_hash.is_zero() && actual_hash == need.preferred_hash;
        if exact_hash {
            return Ok((key, raw.to_vec()));
        }
        let replace = match &best {
            None => true,
            Some((best_ver, best_exact, _, _)) => !best_exact && img.meta.version > *best_ver,
        };
        if replace {
            best = Some((img.meta.version, exact_hash, key, raw.to_vec()));
        }
    }

    best.map(|(_, _, key, bytes)| (key, bytes))
        .ok_or(SysError::Enoent)
}

#[cfg(feature = "gui")]
mod gui_host;
mod memory_host;
#[cfg(feature = "std-host")]
mod std_host;

#[cfg(feature = "gui")]
pub use gui_host::GuiBridge;
pub use memory_host::MemoryHost;
#[cfg(feature = "std-host")]
pub use std_host::{MountedDir, MountedDynaDir, StdHost};
