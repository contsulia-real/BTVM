use crate::core::{self, Width};
use crate::host::{IoOpOutcome, SysError};
use crate::memory::AccessKind;
use crate::net::{
    MAX_NET_ADDR_BYTES, MAX_NET_HOST_BYTES, MAX_POLL_FDS, MAX_UDP_PACKET_BYTES, NET_CTL_LOCAL_ADDR,
    NET_CTL_PEER_ADDR, NET_CTL_SET_BROADCAST, NET_CTL_SET_NODELAY, NET_CTL_SET_NONBLOCK,
    NET_CTL_SET_READ_TIMEOUT, NET_CTL_SET_WRITE_TIMEOUT, NET_CTL_SHUTDOWN, NET_CTL_TLS_UPGRADE,
    NET_CTL_UDP_CONNECT, NetCtlResult, NetShutdown, PollEntry, decode_poll_mask,
};

use super::Vm;
use super::syscall::SyscallOutcome;

impl Vm {
    pub(super) fn read_net_w27_block<const N: usize>(
        &mut self,
        addr: i64,
    ) -> Result<[i64; N], SysError> {
        let trit_len = i128::from(N as i64) * 27;
        self.memory
            .check_range(i128::from(addr), trit_len, AccessKind::Read)
            .map_err(|_| SysError::Efault)?;
        let memory = Self::exclusive(&mut self.memory);
        let mut out = [0_i64; N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = memory.read_int_exclusive_unchecked(addr + (i as i64) * 27, Width::W27);
        }
        Ok(out)
    }

    pub(super) fn read_net_utf8(
        &mut self,
        ptr: i64,
        len: i64,
        max_bytes: i64,
    ) -> Result<String, SysError> {
        if len < 1 || len > max_bytes {
            return Err(SysError::Einval);
        }
        let trit_len = i128::from(len) * 9;
        self.memory
            .check_range(i128::from(ptr), trit_len, AccessKind::Read)
            .map_err(|_| SysError::Efault)?;
        let n = usize::try_from(len).map_err(|_| SysError::Enomem)?;
        let mut bytes = Vec::with_capacity(n);
        let memory = Self::exclusive(&mut self.memory);
        for i in 0..n {
            let val = memory.read_int_exclusive_unchecked(ptr + (i as i64) * 9, Width::W9);
            if !(0..=255).contains(&val) {
                return Err(SysError::Einval);
            }
            bytes.push(val as u8);
        }
        String::from_utf8(bytes).map_err(|_| SysError::Einval)
    }

    pub(super) fn validate_write_trytes(
        &self,
        buf: i64,
        cap: i64,
        resp_addr: i64,
    ) -> Result<(), SysError> {
        if cap < 0 {
            return Err(SysError::Einval);
        }
        if cap > 0 {
            let trit_len = i128::from(cap) * 9;
            self.memory
                .check_range(i128::from(buf), trit_len, AccessKind::Write)
                .map_err(|_| SysError::Efault)?;
            if Self::ranges_overlap(i128::from(buf), trit_len, i128::from(resp_addr), 81) {
                return Err(SysError::Einval);
            }
        }
        Ok(())
    }

    pub(super) fn write_trytes_slice(&mut self, buf: i64, cap: i64, bytes: &[u8]) -> i64 {
        let written = bytes.len().min(cap.max(0) as usize);
        if written > 0 {
            let memory = Self::exclusive(&mut self.memory);
            for (i, &byte) in bytes[..written].iter().enumerate() {
                memory
                    .write_int_unchecked(buf + (i as i64) * 9, Width::W9, i64::from(byte))
                    .expect("u8 fits W9");
            }
        }
        written as i64
    }

    pub(super) fn dispatch_net_syscall(
        &mut self,
        controller_idx: usize,
        resp_addr: i64,
        nr: i64,
        args: [i64; 4],
    ) -> SyscallOutcome {
        match nr {
            // 36 SYS_NET_TCP_LISTEN(addr_buf, addr_len, backlog, flags)
            36 => SyscallOutcome::Done(self.sys_net_tcp_listen(args)),
            // 37 SYS_NET_TCP_ACCEPT(listener_fd, peer_buf, peer_cap, timeout_ms)
            37 => self.sys_net_tcp_accept(resp_addr, args),
            // 38 SYS_NET_TCP_CONNECT(addr_buf, addr_len, timeout_ms, flags)
            38 => self.sys_net_tcp_connect(controller_idx, args),
            // 39 SYS_NET_UDP_BIND(addr_buf, addr_len, flags, -)
            39 => SyscallOutcome::Done(self.sys_net_udp_bind(args)),
            // 40 SYS_NET_UDP_SENDTO(udp_fd, desc_addr, mode, flags)
            40 => SyscallOutcome::Done(self.sys_net_udp_sendto(args)),
            // 41 SYS_NET_UDP_RECVFROM(udp_fd, desc_addr, mode, timeout_ms)
            41 => self.sys_net_udp_recvfrom(resp_addr, args),
            // 42 SYS_NET_CTL(fd, cmd, arg0, arg1)
            42 => self.sys_net_ctl(resp_addr, args),
            // 43 SYS_NET_POLL(entries_buf, count, timeout_ms, -)
            43 => self.sys_net_poll(resp_addr, args),
            // 44 SYS_NET_RESOLVE(host_buf, host_len, out_buf, out_cap)
            44 => SyscallOutcome::Done(self.sys_net_resolve(resp_addr, args)),
            _ => SyscallOutcome::Done(Err(SysError::Enosys)),
        }
    }

    fn sys_net_tcp_listen(&mut self, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [addr_buf, addr_len, backlog, flags] = args;
        if flags != 0 {
            return Err(SysError::Einval);
        }
        let addr = self.read_net_utf8(addr_buf, addr_len, MAX_NET_ADDR_BYTES)?;
        let (fd, port) = self.host.net_tcp_listen(&addr, backlog, flags)?;
        Ok((fd, i64::from(port)))
    }

    fn sys_net_tcp_accept(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [listener_fd, peer_buf, peer_cap, timeout_ms] = args;
        if timeout_ms < -1 || peer_cap < 0 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        if let Err(err) = self.validate_write_trytes(peer_buf, peer_cap, resp_addr) {
            return SyscallOutcome::Done(Err(err));
        }
        match self.host.net_tcp_accept(listener_fd, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
            IoOpOutcome::Ready(Ok((stream_fd, peer_addr))) => {
                let peer_bytes = peer_addr.as_bytes();
                let _written = self.write_trytes_slice(peer_buf, peer_cap, peer_bytes);
                SyscallOutcome::Done(Ok((stream_fd, peer_bytes.len() as i64)))
            }
        }
    }

    fn sys_net_tcp_connect(&mut self, controller_idx: usize, args: [i64; 4]) -> SyscallOutcome {
        let [addr_buf, addr_len, timeout_ms, flags] = args;
        if timeout_ms < -1 || flags != 0 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        let addr = match self.read_net_utf8(addr_buf, addr_len, MAX_NET_ADDR_BYTES) {
            Ok(a) => a,
            Err(err) => return SyscallOutcome::Done(Err(err)),
        };
        match self
            .host
            .net_tcp_connect(controller_idx, &addr, timeout_ms, flags)
        {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Ok(fd)) => SyscallOutcome::Done(Ok((fd, 0))),
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
        }
    }

    fn sys_net_udp_bind(&mut self, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [addr_buf, addr_len, flags, _] = args;
        if flags != 0 {
            return Err(SysError::Einval);
        }
        let addr = self.read_net_utf8(addr_buf, addr_len, MAX_NET_ADDR_BYTES)?;
        let (fd, port) = self.host.net_udp_bind(&addr, flags)?;
        Ok((fd, i64::from(port)))
    }

    fn sys_net_udp_sendto(&mut self, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [udp_fd, desc_addr, mode, flags] = args;
        if flags != 0 || !matches!(mode, 0 | 1) {
            return Err(SysError::Einval);
        }
        let [addr_buf, addr_len, data_buf, data_count] = self.read_net_w27_block::<4>(desc_addr)?;
        if data_count < 0 || (mode == 1 && data_count % 5 != 0) {
            return Err(SysError::Einval);
        }
        let byte_len = if mode == 0 {
            data_count
        } else {
            data_count / 5
        };
        if byte_len > MAX_UDP_PACKET_BYTES as i64 {
            return Err(SysError::Einval);
        }
        let addr = self.read_net_utf8(addr_buf, addr_len, MAX_NET_ADDR_BYTES)?;
        let trit_len = if mode == 0 {
            i128::from(data_count) * 9
        } else {
            i128::from(data_count)
        };
        if data_count > 0 {
            self.memory
                .check_range(i128::from(data_buf), trit_len, AccessKind::Read)
                .map_err(|_| SysError::Efault)?;
            if mode == 0 {
                self.memory
                    .validate_byte_trytes_exclusive(data_buf, data_count)?;
            }
        }
        let byte_count = byte_len as usize;
        let raw = if byte_count == 0 {
            Vec::new()
        } else if mode == 0 {
            let mut bytes = Vec::with_capacity(byte_count);
            let memory = Self::exclusive(&mut self.memory);
            for i in 0..byte_count {
                let val = memory.read_int_exclusive_unchecked(data_buf + (i as i64) * 9, Width::W9);
                bytes.push(val as u8);
            }
            bytes
        } else {
            let mut trits = vec![0; byte_count * 5];
            Self::exclusive(&mut self.memory)
                .read_trits_into_exclusive_unchecked(data_buf, &mut trits);
            trits
                .as_chunks::<5>()
                .0
                .iter()
                .copied()
                .map(core::pack_5trits)
                .collect()
        };
        let sent_bytes = self.host.net_udp_sendto(udp_fd, &addr, &raw, flags)?;
        let sent_units = if mode == 0 {
            sent_bytes as i64
        } else {
            (sent_bytes * 5) as i64
        };
        Ok((sent_units, 0))
    }

    fn sys_net_udp_recvfrom(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [udp_fd, desc_addr, mode, timeout_ms] = args;
        if timeout_ms < -1 || !matches!(mode, 0 | 1) {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        let [
            peer_buf,
            peer_cap,
            data_buf,
            data_cap,
            _out_peer_len,
            _reserved,
        ] = match self.read_net_w27_block::<6>(desc_addr) {
            Ok(b) => b,
            Err(err) => return SyscallOutcome::Done(Err(err)),
        };
        if peer_cap < 0 || data_cap < 0 || (mode == 1 && data_cap % 5 != 0) {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        if let Err(err) = self.validate_write_trytes(peer_buf, peer_cap, resp_addr) {
            return SyscallOutcome::Done(Err(err));
        }
        let data_trit_len = if mode == 0 {
            i128::from(data_cap) * 9
        } else {
            i128::from(data_cap)
        };
        if data_cap > 0 {
            if self
                .memory
                .check_range(i128::from(data_buf), data_trit_len, AccessKind::Write)
                .is_err()
            {
                return SyscallOutcome::Done(Err(SysError::Efault));
            }
            if Self::ranges_overlap(
                i128::from(data_buf),
                data_trit_len,
                i128::from(resp_addr),
                81,
            ) {
                return SyscallOutcome::Done(Err(SysError::Einval));
            }
        }
        let byte_cap = if mode == 0 { data_cap } else { data_cap / 5 };
        let cap = byte_cap.min(MAX_UDP_PACKET_BYTES as i64) as usize;
        let mut raw = vec![0u8; cap];
        let (recv_bytes, peer_addr) = match self.host.net_udp_recvfrom(udp_fd, &mut raw, timeout_ms)
        {
            IoOpOutcome::WouldBlock { timeout_ms } => return SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Ok(res)) => res,
            IoOpOutcome::Ready(Err(err)) => return SyscallOutcome::Done(Err(err)),
        };
        if recv_bytes > raw.len() {
            return SyscallOutcome::Done(Err(SysError::Eio));
        }
        let peer_bytes = peer_addr.as_bytes();
        if mode == 0 {
            self.write_trytes_slice(peer_buf, peer_cap, peer_bytes);
            self.write_trytes_slice(data_buf, data_cap, &raw[..recv_bytes]);
            SyscallOutcome::Done(Ok((recv_bytes as i64, peer_bytes.len() as i64)))
        } else {
            let mut trits = Vec::with_capacity(recv_bytes * 5);
            for &byte in &raw[..recv_bytes] {
                let Ok(block) = core::unpack_5trits(byte) else {
                    return SyscallOutcome::Done(Err(SysError::Eio));
                };
                trits.extend_from_slice(&block);
            }
            self.write_trytes_slice(peer_buf, peer_cap, peer_bytes);
            if !trits.is_empty() {
                Self::exclusive(&mut self.memory).write_trits_unchecked(data_buf, &trits);
            }
            SyscallOutcome::Done(Ok(((recv_bytes * 5) as i64, peer_bytes.len() as i64)))
        }
    }

    fn sys_net_ctl(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [fd, cmd, arg0, arg1] = args;
        if cmd == NET_CTL_TLS_UPGRADE {
            let server_name = match self.read_net_utf8(arg0, arg1, MAX_NET_HOST_BYTES) {
                Ok(name) => name,
                Err(err) => return SyscallOutcome::Done(Err(err)),
            };
            return match self.host.net_tls_upgrade(fd, &server_name) {
                IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
                IoOpOutcome::Ready(Ok(())) => SyscallOutcome::Done(Ok((0, 0))),
                IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
            };
        }
        if cmd == NET_CTL_UDP_CONNECT {
            let addr = match self.read_net_utf8(arg0, arg1, MAX_NET_ADDR_BYTES) {
                Ok(addr) => addr,
                Err(err) => return SyscallOutcome::Done(Err(err)),
            };
            return SyscallOutcome::Done(self.host.net_udp_connect(fd, &addr).map(|()| (0, 0)));
        }
        let res = (|| -> Result<(i64, i64), SysError> {
            match cmd {
                NET_CTL_SHUTDOWN => {
                    let _ = NetShutdown::from_word(arg0)?;
                }
                NET_CTL_SET_NONBLOCK => {
                    if !matches!(arg0, -1..=1) {
                        return Err(SysError::Einval);
                    }
                }
                NET_CTL_SET_READ_TIMEOUT
                | NET_CTL_SET_WRITE_TIMEOUT
                | NET_CTL_SET_NODELAY
                | NET_CTL_SET_BROADCAST => {}
                NET_CTL_LOCAL_ADDR | NET_CTL_PEER_ADDR => {
                    self.validate_write_trytes(arg0, arg1, resp_addr)?;
                }
                _ => return Err(SysError::Einval),
            }
            match self.host.net_ctl(fd, cmd, arg0, arg1)? {
                NetCtlResult::Unit => Ok((0, 0)),
                NetCtlResult::Addr(addr) => {
                    let bytes = addr.as_bytes();
                    let written = self.write_trytes_slice(arg0, arg1, bytes);
                    Ok((written, bytes.len() as i64))
                }
            }
        })();
        SyscallOutcome::Done(res)
    }

    fn sys_net_poll(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [entries_buf, count, timeout_ms, _] = args;
        if count < 0 || count > MAX_POLL_FDS as i64 || timeout_ms < -1 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        let n = count as usize;
        if n > 0 {
            let trit_len = i128::from(count) * 81;
            if self
                .memory
                .check_range(i128::from(entries_buf), trit_len, AccessKind::Read)
                .is_err()
                || self
                    .memory
                    .check_range(i128::from(entries_buf), trit_len, AccessKind::Write)
                    .is_err()
            {
                return SyscallOutcome::Done(Err(SysError::Efault));
            }
            if Self::ranges_overlap(i128::from(entries_buf), trit_len, i128::from(resp_addr), 81) {
                return SyscallOutcome::Done(Err(SysError::Einval));
            }
        }
        let mut entries = Vec::with_capacity(n);
        {
            let memory = Self::exclusive(&mut self.memory);
            for i in 0..n {
                let base = entries_buf + (i as i64) * 81;
                let fd = memory.read_int_exclusive_unchecked(base, Width::W27);
                let events = memory.read_int_exclusive_unchecked(base + 27, Width::W27);
                if let Err(err) = decode_poll_mask(events) {
                    return SyscallOutcome::Done(Err(err));
                }
                entries.push(PollEntry {
                    fd,
                    events,
                    revents: 0,
                });
            }
        }
        match self.host.net_poll(&mut entries, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
            IoOpOutcome::Ready(Ok(ready_count)) => {
                let memory = Self::exclusive(&mut self.memory);
                for (i, entry) in entries.iter().enumerate() {
                    memory
                        .write_int_unchecked(
                            entries_buf + (i as i64) * 81 + 54,
                            Width::W27,
                            entry.revents,
                        )
                        .expect("poll revents fits W27");
                }
                SyscallOutcome::Done(Ok((ready_count as i64, 0)))
            }
        }
    }

    fn sys_net_resolve(&mut self, resp_addr: i64, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [host_buf, host_len, out_buf, out_cap] = args;
        if out_cap < 0 {
            return Err(SysError::Einval);
        }
        let host = self.read_net_utf8(host_buf, host_len, MAX_NET_HOST_BYTES)?;
        self.validate_write_trytes(out_buf, out_cap, resp_addr)?;
        let addrs = self.host.net_resolve(&host)?;
        let joined = addrs.join("\n");
        let bytes = joined.as_bytes();
        let written = self.write_trytes_slice(out_buf, out_cap, bytes);
        Ok((written, bytes.len() as i64))
    }
}
