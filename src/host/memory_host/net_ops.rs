use crate::host::{IoOpOutcome, SysError};
use crate::net::{NetCtlResult, PollEntry, canonical_net_target, normalize_dns_host};
use crate::perm::PermissionKind;

use super::net::MemNetPollTarget;
use super::{MemFd, MemoryHost};

impl MemoryHost {
    pub(super) fn net_tcp_listen_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (id, port) = self.net.tcp_listen(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, MemFd::TcpListener { id });
        Ok((fd, port))
    }

    pub(super) fn net_tcp_accept_impl(
        &mut self,
        listener_fd: i64,
        timeout_ms: i64,
    ) -> IoOpOutcome<(i64, String)> {
        let Some(&MemFd::TcpListener { id }) = self.fds.get(&listener_fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        match self.net.tcp_accept(id, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => IoOpOutcome::WouldBlock { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => IoOpOutcome::Ready(Err(err)),
            IoOpOutcome::Ready(Ok((end_id, peer))) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, MemFd::TcpStream { end_id });
                IoOpOutcome::Ready(Ok((fd, peer)))
            }
        }
    }

    pub(super) fn net_tcp_connect_impl(&mut self, addr: &str) -> IoOpOutcome<i64> {
        let (host, _, canon) = match canonical_net_target(addr) {
            Ok(parsed) => parsed,
            Err(err) => return IoOpOutcome::Ready(Err(err)),
        };
        if let Err(err) = self.authorize_net_connect(&host, &canon) {
            return IoOpOutcome::Ready(Err(err));
        }
        match self.net.tcp_connect(addr) {
            Ok(end_id) => {
                let fd = self.alloc_fd();
                self.fds.insert(fd, MemFd::TcpStream { end_id });
                IoOpOutcome::Ready(Ok(fd))
            }
            Err(err) => IoOpOutcome::Ready(Err(err)),
        }
    }

    pub(super) fn net_udp_bind_impl(&mut self, addr: &str) -> Result<(i64, u16), SysError> {
        let (_, _, canon) = canonical_net_target(addr)?;
        self.authorize_net(PermissionKind::NetListen, &canon)?;
        let (id, port) = self.net.udp_bind(addr)?;
        let fd = self.alloc_fd();
        self.fds.insert(fd, MemFd::UdpSocket { id });
        Ok((fd, port))
    }

    pub(super) fn net_udp_sendto_impl(
        &mut self,
        fd: i64,
        addr: &str,
        data: &[u8],
    ) -> Result<usize, SysError> {
        let Some(&MemFd::UdpSocket { id }) = self.fds.get(&fd) else {
            return Err(SysError::Ebadf);
        };
        let (host, _, canon) = canonical_net_target(addr)?;
        self.authorize_net_connect(&host, &canon)?;
        self.net.udp_sendto(id, addr, data)
    }

    pub(super) fn net_udp_recvfrom_impl(
        &mut self,
        fd: i64,
        buf: &mut [u8],
        timeout_ms: i64,
    ) -> IoOpOutcome<(usize, String)> {
        let Some(&MemFd::UdpSocket { id }) = self.fds.get(&fd) else {
            return IoOpOutcome::Ready(Err(SysError::Ebadf));
        };
        self.net.udp_recvfrom(id, buf, timeout_ms)
    }

    pub(super) fn net_ctl_impl(
        &mut self,
        fd: i64,
        cmd: i64,
        arg0: i64,
    ) -> Result<NetCtlResult, SysError> {
        match *self.fds.get(&fd).ok_or(SysError::Ebadf)? {
            MemFd::TcpListener { id } => self.net.ctl_listener(id, cmd, arg0),
            MemFd::TcpStream { end_id } => self.net.ctl_stream(end_id, cmd, arg0),
            MemFd::UdpSocket { id } => self.net.ctl_udp(id, cmd, arg0),
            _ => Err(SysError::Ebadf),
        }
    }

    pub(super) fn net_poll_impl(
        &mut self,
        entries: &mut [PollEntry],
        timeout_ms: i64,
    ) -> IoOpOutcome<usize> {
        let mut targets = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            let target = match self.fds.get(&entry.fd) {
                Some(&MemFd::TcpListener { id }) => MemNetPollTarget::TcpListener(id),
                Some(&MemFd::TcpStream { end_id }) => MemNetPollTarget::TcpStream(end_id),
                Some(&MemFd::UdpSocket { id }) => MemNetPollTarget::UdpSocket(id),
                _ => return IoOpOutcome::Ready(Err(SysError::Ebadf)),
            };
            targets.push(target);
        }
        self.net.poll(&targets, entries, timeout_ms)
    }

    pub(super) fn net_resolve_impl(&mut self, host: &str) -> Result<Vec<String>, SysError> {
        let norm = normalize_dns_host(host)?;
        self.authorize_net(PermissionKind::NetDns, &norm)?;
        self.net.resolve_host(&norm)
    }
}
