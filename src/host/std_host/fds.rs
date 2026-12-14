use std::io::{Read, Seek, SeekFrom, Write};

use cap_std::fs::{File, OpenOptions};

use super::net::{self, StdTcpListener, StdTcpStream, StdUdpSocket};
use super::{StdHost, map_io_error};
use crate::core::H;
use crate::host::{
    FileKind, Host, IoOpOutcome, OpenFlags, SeekWhence, Stat, SysError, normalized_key,
    validate_relative_path,
};
use crate::perm::PermissionKind;

pub(super) enum StdFd {
    Stdin(Box<dyn Read>),
    Stdout(Box<dyn Write>),
    Stderr(Box<dyn Write>),
    File {
        file: File,
        read: bool,
        write: bool,
    },
    TcpListener(StdTcpListener),
    TcpStream(StdTcpStream),
    UdpSocket(StdUdpSocket),
    QuicListener {
        id: usize,
        nonblocking: bool,
        read_timeout_ms: Option<i64>,
    },
    QuicConn {
        id: usize,
        nonblocking: bool,
        read_timeout_ms: Option<i64>,
        write_timeout_ms: Option<i64>,
    },
    QuicStream {
        id: usize,
        nonblocking: bool,
        read_timeout_ms: Option<i64>,
        write_timeout_ms: Option<i64>,
    },
}

impl StdHost {
    pub(super) fn read_fd(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
        let quic_stream = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            StdFd::Stdin(reader) => {
                if buf.is_empty() {
                    return Ok(0);
                }
                return reader.read(buf).map_err(map_io_error);
            }
            StdFd::Stdout(_)
            | StdFd::Stderr(_)
            | StdFd::TcpListener(_)
            | StdFd::QuicListener { .. }
            | StdFd::QuicConn { .. } => return Err(SysError::Ebadf),
            StdFd::TcpStream(stream) => {
                return match net::tcp_read(stream, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                };
            }
            StdFd::UdpSocket(sock) => {
                return match net::udp_read(sock, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                };
            }
            StdFd::QuicStream { id, .. } => *id,
            StdFd::File { file, read, .. } => {
                if !*read {
                    return Err(SysError::Ebadf);
                }
                if buf.is_empty() {
                    return Ok(0);
                }
                return file.read(buf).map_err(map_io_error);
            }
        };
        match self.quic_stream_read(quic_stream, buf, true, None) {
            IoOpOutcome::Ready(res) => res,
            IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
        }
    }

    pub(super) fn write_fd(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
        let quic_stream = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            StdFd::Stdout(writer) | StdFd::Stderr(writer) => {
                if buf.is_empty() {
                    return Ok(0);
                }
                let n = writer.write(buf).map_err(map_io_error)?;
                writer.flush().map_err(map_io_error)?;
                return Ok(n);
            }
            StdFd::Stdin(_)
            | StdFd::TcpListener(_)
            | StdFd::QuicListener { .. }
            | StdFd::QuicConn { .. } => return Err(SysError::Ebadf),
            StdFd::TcpStream(stream) => {
                return match net::tcp_write(stream, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                };
            }
            StdFd::UdpSocket(sock) => {
                return match net::udp_write(sock, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                };
            }
            StdFd::QuicStream { id, .. } => *id,
            StdFd::File { file, write, .. } => {
                if !*write {
                    return Err(SysError::Ebadf);
                }
                if buf.is_empty() {
                    return Ok(0);
                }
                return file.write(buf).map_err(map_io_error);
            }
        };
        match self.quic_stream_write(quic_stream, buf, true, None) {
            IoOpOutcome::Ready(res) => res,
            IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
        }
    }

    pub(super) fn open_fd(
        &mut self,
        dir_id: i64,
        path: &str,
        flags: OpenFlags,
    ) -> Result<i64, SysError> {
        let rel = validate_relative_path(path)?;
        let mut opts = OpenOptions::new();
        opts.read(flags.read)
            .write(flags.write)
            .create(flags.create)
            .truncate(flags.truncate)
            .append(flags.append);
        let file = if dir_id == -1 {
            if self.manifest_fs_root.is_none() {
                return Err(SysError::Enoent);
            }
            let key = normalized_key(path)?;
            let kind = if flags.needs_write_access() {
                PermissionKind::FsRw
            } else {
                PermissionKind::FsRead
            };
            self.authorize(kind, &key)?;
            let root = self.manifest_fs_root.as_ref().ok_or(SysError::Enoent)?;
            root.open_with(&rel, &opts).map_err(map_io_error)?
        } else {
            let idx = usize::try_from(dir_id).map_err(|_| SysError::Enoent)?;
            let mounted = self.dirs.get(idx).ok_or(SysError::Enoent)?;
            if mounted.read_only && flags.needs_write_access() {
                return Err(SysError::Eacces);
            }
            mounted.dir.open_with(&rel, &opts).map_err(map_io_error)?
        };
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

    pub(super) fn close_fd(&mut self, fd: i64) -> Result<(), SysError> {
        #[allow(unused_mut)]
        let mut removed = self.fds.remove(&fd).ok_or(SysError::Ebadf)?;
        #[cfg(feature = "tls")]
        if let StdFd::TcpStream(stream) = &mut removed {
            super::tls::tls_close_notify(stream);
        }
        match removed {
            StdFd::QuicListener { id, .. } => self.quic_close_listener(id),
            StdFd::QuicConn { id, .. } => self.quic_close_conn(id, 0),
            StdFd::QuicStream { id, .. } => self.quic_close_stream(id),
            StdFd::TcpListener(_) | StdFd::TcpStream(_) | StdFd::UdpSocket(_) => {
                self.net.mark_progress();
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn seek_fd(
        &mut self,
        fd: i64,
        offset: i64,
        whence: SeekWhence,
    ) -> Result<i64, SysError> {
        let file = match self.fds.get_mut(&fd).ok_or(SysError::Ebadf)? {
            StdFd::File { file, .. } => file,
            _ => return Err(SysError::Espipe),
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

    pub(super) fn stat_fd(&mut self, fd: i64) -> Result<Stat, SysError> {
        match self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            StdFd::Stdin(_)
            | StdFd::Stdout(_)
            | StdFd::Stderr(_)
            | StdFd::TcpStream(_)
            | StdFd::QuicStream { .. } => Ok(Stat {
                size: 0,
                kind: FileKind::Stream,
            }),
            StdFd::TcpListener(_)
            | StdFd::UdpSocket(_)
            | StdFd::QuicListener { .. }
            | StdFd::QuicConn { .. } => Ok(Stat {
                size: 0,
                kind: FileKind::Other,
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

    pub(super) fn read_cooperative_fd(&mut self, fd: i64, buf: &mut [u8]) -> IoOpOutcome<usize> {
        match self.fds.get_mut(&fd) {
            Some(StdFd::TcpStream(stream)) => {
                let outcome = net::tcp_read(stream, buf);
                if matches!(outcome, IoOpOutcome::Ready(Ok(n)) if n > 0) {
                    self.net.mark_progress();
                }
                return outcome;
            }
            Some(StdFd::UdpSocket(sock)) => {
                let outcome = net::udp_read(sock, buf);
                if matches!(outcome, IoOpOutcome::Ready(Ok(_))) {
                    self.net.mark_progress();
                }
                return outcome;
            }
            Some(&mut StdFd::QuicStream {
                id,
                nonblocking,
                read_timeout_ms,
                ..
            }) => {
                return self.quic_stream_read(id, buf, nonblocking, read_timeout_ms);
            }
            _ => {}
        }
        IoOpOutcome::Ready(self.read_fd(fd, buf))
    }

    pub(super) fn write_cooperative_fd(&mut self, fd: i64, buf: &[u8]) -> IoOpOutcome<usize> {
        match self.fds.get_mut(&fd) {
            Some(StdFd::TcpStream(stream)) => {
                let outcome = net::tcp_write(stream, buf);
                if matches!(outcome, IoOpOutcome::Ready(Ok(n)) if n > 0) {
                    self.net.mark_progress();
                }
                return outcome;
            }
            Some(StdFd::UdpSocket(sock)) => {
                let outcome = net::udp_write(sock, buf);
                if matches!(outcome, IoOpOutcome::Ready(Ok(_))) {
                    self.net.mark_progress();
                }
                return outcome;
            }
            Some(&mut StdFd::QuicStream {
                id,
                nonblocking,
                write_timeout_ms,
                ..
            }) => {
                return self.quic_stream_write(id, buf, nonblocking, write_timeout_ms);
            }
            _ => {}
        }
        IoOpOutcome::Ready(self.write_fd(fd, buf))
    }
}
