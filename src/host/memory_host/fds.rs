use crate::core::H;
use crate::host::{FileKind, Host, IoOpOutcome, OpenFlags, SeekWhence, Stat, SysError};
use crate::perm::PermissionKind;

use super::{MemFd, MemoryHost, normalized_key};

impl MemoryHost {
    pub(super) fn read_fd(&mut self, fd: i64, buf: &mut [u8]) -> Result<usize, SysError> {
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
            MemFd::Stdout
            | MemFd::Stderr
            | MemFd::PipeWrite { .. }
            | MemFd::TcpListener { .. }
            | MemFd::QuicListener { .. }
            | MemFd::QuicConn { .. } => Err(SysError::Ebadf),
            MemFd::TcpStream { end_id } => {
                let id = *end_id;
                match self.net.tcp_read(id, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                }
            }
            MemFd::UdpSocket { id } => {
                let sock_id = *id;
                match self.net.udp_read(sock_id, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                }
            }
            MemFd::QuicStream { end_id } => {
                let id = *end_id;
                match self.quic.stream_read(id, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                }
            }
            MemFd::PipeRead { pipe_id } => {
                let pipe = self.pipes.get_mut(pipe_id).ok_or(SysError::Ebadf)?;
                if pipe.buf.is_empty() {
                    if pipe.closed_write {
                        return Ok(0);
                    }
                    return Err(SysError::Eagain);
                }
                let n = pipe.buf.len().min(buf.len());
                for slot in &mut buf[..n] {
                    *slot = pipe.buf.pop_front().unwrap();
                }
                Ok(n)
            }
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

    pub(super) fn write_fd(&mut self, fd: i64, buf: &[u8]) -> Result<usize, SysError> {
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
            MemFd::Stdin { .. }
            | MemFd::PipeRead { .. }
            | MemFd::TcpListener { .. }
            | MemFd::QuicListener { .. }
            | MemFd::QuicConn { .. } => Err(SysError::Ebadf),
            MemFd::TcpStream { end_id } => {
                let id = *end_id;
                match self.net.tcp_write(id, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                }
            }
            MemFd::UdpSocket { id } => {
                let sock_id = *id;
                match self.net.udp_write(sock_id, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                }
            }
            MemFd::QuicStream { end_id } => {
                let id = *end_id;
                match self.quic.stream_write(id, buf) {
                    IoOpOutcome::Ready(res) => res,
                    IoOpOutcome::WouldBlock { .. } => Err(SysError::Eagain),
                }
            }
            MemFd::PipeWrite { pipe_id } => {
                let pipe = self.pipes.get_mut(pipe_id).ok_or(SysError::Ebadf)?;
                if pipe.closed_write {
                    return Err(SysError::Espipe);
                }
                pipe.buf.extend(buf);
                Ok(buf.len())
            }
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

    pub(super) fn open_fd(
        &mut self,
        dir_id: i64,
        path: &str,
        flags: OpenFlags,
    ) -> Result<i64, SysError> {
        let key = normalized_key(path)?;
        let idx = if dir_id == -1 {
            let manifest_idx = self.manifest_dir_id.ok_or(SysError::Enoent)?;
            let kind = if flags.needs_write_access() {
                PermissionKind::FsRw
            } else {
                PermissionKind::FsRead
            };
            self.authorize(kind, &key)?;
            manifest_idx
        } else {
            usize::try_from(dir_id).map_err(|_| SysError::Enoent)?
        };
        let dir = self.dirs.get_mut(idx).ok_or(SysError::Enoent)?;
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

    pub(super) fn close_fd(&mut self, fd: i64) -> Result<(), SysError> {
        let removed = self.fds.remove(&fd).ok_or(SysError::Ebadf)?;
        match removed {
            MemFd::PipeWrite { pipe_id } => {
                if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
                    pipe.closed_write = true;
                }
            }
            MemFd::TcpListener { id } => self.net.close_listener(id),
            MemFd::TcpStream { end_id } => self.net.close_stream(end_id),
            MemFd::UdpSocket { id } => self.net.close_udp(id),
            MemFd::QuicListener { id } => self.quic.close_listener(id),
            MemFd::QuicConn { end_id } => self.quic.close_conn(end_id, 0),
            MemFd::QuicStream { end_id } => self.quic.close_stream(end_id),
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
        let (dir_id, key, cur) = match self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::File {
                dir_id, key, pos, ..
            } => (*dir_id, key.clone(), *pos),
            _ => return Err(SysError::Espipe),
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

    pub(super) fn stat_fd(&mut self, fd: i64) -> Result<Stat, SysError> {
        match self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::Stdin { .. }
            | MemFd::Stdout
            | MemFd::Stderr
            | MemFd::PipeRead { .. }
            | MemFd::PipeWrite { .. }
            | MemFd::TcpStream { .. }
            | MemFd::QuicStream { .. } => Ok(Stat {
                size: 0,
                kind: FileKind::Stream,
            }),
            MemFd::TcpListener { .. }
            | MemFd::UdpSocket { .. }
            | MemFd::QuicListener { .. }
            | MemFd::QuicConn { .. } => Ok(Stat {
                size: 0,
                kind: FileKind::Other,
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

    pub(super) fn read_cooperative_fd(&mut self, fd: i64, buf: &mut [u8]) -> IoOpOutcome<usize> {
        if self.fail_next_io {
            self.fail_next_io = false;
            return IoOpOutcome::Ready(Err(SysError::Eio));
        }
        match self.fds.get(&fd) {
            Some(&MemFd::TcpStream { end_id }) => return self.net.tcp_read(end_id, buf),
            Some(&MemFd::UdpSocket { id }) => return self.net.udp_read(id, buf),
            Some(&MemFd::QuicStream { end_id }) => return self.quic.stream_read(end_id, buf),
            Some(&MemFd::PipeRead { pipe_id }) => {
                let Some(pipe) = self.pipes.get_mut(&pipe_id) else {
                    return IoOpOutcome::Ready(Err(SysError::Ebadf));
                };
                if !pipe.buf.is_empty() {
                    let n = pipe.buf.len().min(buf.len());
                    for slot in &mut buf[..n] {
                        *slot = pipe.buf.pop_front().unwrap();
                    }
                    return IoOpOutcome::Ready(Ok(n));
                }
                if pipe.closed_write {
                    return IoOpOutcome::Ready(Ok(0));
                }
                if pipe.blocking {
                    return IoOpOutcome::WouldBlock {
                        timeout_ms: pipe.read_timeout_ms,
                    };
                }
                return IoOpOutcome::Ready(Err(SysError::Eagain));
            }
            _ => {}
        }
        IoOpOutcome::Ready(self.read_fd(fd, buf))
    }

    pub(super) fn write_cooperative_fd(&mut self, fd: i64, buf: &[u8]) -> IoOpOutcome<usize> {
        if self.fail_next_io {
            self.fail_next_io = false;
            return IoOpOutcome::Ready(Err(SysError::Eio));
        }
        match self.fds.get(&fd) {
            Some(&MemFd::TcpStream { end_id }) => return self.net.tcp_write(end_id, buf),
            Some(&MemFd::UdpSocket { id }) => return self.net.udp_write(id, buf),
            Some(&MemFd::QuicStream { end_id }) => return self.quic.stream_write(end_id, buf),
            _ => {}
        }
        IoOpOutcome::Ready(self.write_fd(fd, buf))
    }
}
