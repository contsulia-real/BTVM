use crate::core::{self, Width};
use crate::host::{IoOpOutcome, SysError};
use crate::memory::AccessKind;
use crate::net::{
    MAX_NET_ADDR_BYTES, MAX_NET_HOST_BYTES, MAX_QUIC_ALPN_BYTES, MAX_QUIC_CERT_BYTES,
    MAX_QUIC_DATAGRAM_BYTES, QUIC_CTL_ALPN, QUIC_CTL_CLOSE, QUIC_CTL_LOCAL_ADDR,
    QUIC_CTL_MAX_DATAGRAM_SIZE, QUIC_CTL_PEER_ADDR, QUIC_CTL_SET_NONBLOCK,
    QUIC_CTL_SET_READ_TIMEOUT, QUIC_CTL_SET_WRITE_TIMEOUT, QUIC_STREAM_BIDI, QUIC_STREAM_UNI,
    QuicCtlResult,
};

use super::Vm;
use super::syscall::SyscallOutcome;

impl Vm {
    fn read_raw_trytes(&mut self, ptr: i64, len: i64, max_bytes: i64) -> Result<Vec<u8>, SysError> {
        if len < 0 || len > max_bytes {
            return Err(SysError::Einval);
        }
        if len == 0 {
            return Ok(Vec::new());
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
        Ok(bytes)
    }

    fn read_optional_utf8(
        &mut self,
        ptr: i64,
        len: i64,
        max_bytes: i64,
    ) -> Result<String, SysError> {
        if len == 0 {
            return Ok(String::new());
        }
        self.read_net_utf8(ptr, len, max_bytes)
    }

    pub(super) fn dispatch_quic_syscall(
        &mut self,
        controller_idx: usize,
        resp_addr: i64,
        nr: i64,
        args: [i64; 4],
    ) -> SyscallOutcome {
        match nr {
            // 54 SYS_NET_QUIC_CONNECT(desc_addr, timeout_ms, flags, -)
            54 => self.sys_net_quic_connect(controller_idx, args),
            // 55 SYS_NET_QUIC_LISTEN(desc_addr, flags, -, -)
            55 => SyscallOutcome::Done(self.sys_net_quic_listen(args)),
            // 56 SYS_NET_QUIC_ACCEPT(listener_fd, peer_buf, peer_cap, timeout_ms)
            56 => self.sys_net_quic_accept(resp_addr, args),
            // 57 SYS_NET_QUIC_OPEN_STREAM(conn_fd, dir_flags, -, -)
            57 => SyscallOutcome::Done(self.sys_net_quic_open_stream(args)),
            // 58 SYS_NET_QUIC_ACCEPT_STREAM(conn_fd, timeout_ms, -, -)
            58 => self.sys_net_quic_accept_stream(args),
            // 59 SYS_NET_QUIC_SEND_DATAGRAM(conn_fd, buf, count, mode)
            59 => SyscallOutcome::Done(self.sys_net_quic_send_datagram(args)),
            // 60 SYS_NET_QUIC_RECV_DATAGRAM(conn_fd, desc_addr, mode, timeout_ms)
            60 => self.sys_net_quic_recv_datagram(resp_addr, args),
            // 61 SYS_NET_QUIC_CTL(fd, cmd, arg0, arg1)
            61 => SyscallOutcome::Done(self.sys_net_quic_ctl(resp_addr, args)),
            _ => SyscallOutcome::Done(Err(SysError::Enosys)),
        }
    }

    fn sys_net_quic_connect(&mut self, controller_idx: usize, args: [i64; 4]) -> SyscallOutcome {
        let [desc_addr, timeout_ms, flags, _] = args;
        if timeout_ms < -1 || flags != 0 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        let [addr_buf, addr_len, sni_buf, sni_len, alpn_buf, alpn_len] =
            match self.read_net_w27_block::<6>(desc_addr) {
                Ok(block) => block,
                Err(err) => return SyscallOutcome::Done(Err(err)),
            };
        let addr = match self.read_net_utf8(addr_buf, addr_len, MAX_NET_ADDR_BYTES) {
            Ok(a) => a,
            Err(err) => return SyscallOutcome::Done(Err(err)),
        };
        let sni = match self.read_optional_utf8(sni_buf, sni_len, MAX_NET_HOST_BYTES) {
            Ok(s) => s,
            Err(err) => return SyscallOutcome::Done(Err(err)),
        };
        let alpn = match self.read_optional_utf8(alpn_buf, alpn_len, MAX_QUIC_ALPN_BYTES) {
            Ok(a) => a,
            Err(err) => return SyscallOutcome::Done(Err(err)),
        };
        match self
            .host
            .net_quic_connect(controller_idx, &addr, &sni, &alpn, timeout_ms, flags)
        {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Ok(conn_fd)) => SyscallOutcome::Done(Ok((conn_fd, 0))),
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
        }
    }

    fn sys_net_quic_listen(&mut self, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [desc_addr, flags, _, _] = args;
        if flags != 0 {
            return Err(SysError::Einval);
        }
        let [
            addr_buf,
            addr_len,
            cert_buf,
            cert_len,
            key_buf,
            key_len,
            alpn_buf,
            alpn_len,
        ] = self.read_net_w27_block::<8>(desc_addr)?;
        let addr = self.read_net_utf8(addr_buf, addr_len, MAX_NET_ADDR_BYTES)?;
        let cert_der = self.read_raw_trytes(cert_buf, cert_len, MAX_QUIC_CERT_BYTES)?;
        let key_der = self.read_raw_trytes(key_buf, key_len, MAX_QUIC_CERT_BYTES)?;
        let alpn = self.read_optional_utf8(alpn_buf, alpn_len, MAX_QUIC_ALPN_BYTES)?;
        let (fd, port) = self
            .host
            .net_quic_listen(&addr, &cert_der, &key_der, &alpn, flags)?;
        Ok((fd, i64::from(port)))
    }

    fn sys_net_quic_accept(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [listener_fd, peer_buf, peer_cap, timeout_ms] = args;
        if timeout_ms < -1 || peer_cap < 0 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        if let Err(err) = self.validate_write_trytes(peer_buf, peer_cap, resp_addr) {
            return SyscallOutcome::Done(Err(err));
        }
        match self.host.net_quic_accept(listener_fd, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
            IoOpOutcome::Ready(Ok((conn_fd, peer_addr))) => {
                let peer_bytes = peer_addr.as_bytes();
                let _written = self.write_trytes_slice(peer_buf, peer_cap, peer_bytes);
                SyscallOutcome::Done(Ok((conn_fd, peer_bytes.len() as i64)))
            }
        }
    }

    fn sys_net_quic_open_stream(&mut self, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [conn_fd, dir_flags, _, _] = args;
        let is_bidi = match dir_flags {
            QUIC_STREAM_BIDI => true,
            QUIC_STREAM_UNI => false,
            _ => return Err(SysError::Einval),
        };
        let stream_fd = self.host.net_quic_open_stream(conn_fd, is_bidi)?;
        Ok((stream_fd, 0))
    }

    fn sys_net_quic_accept_stream(&mut self, args: [i64; 4]) -> SyscallOutcome {
        let [conn_fd, timeout_ms, _, _] = args;
        if timeout_ms < -1 {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        match self.host.net_quic_accept_stream(conn_fd, timeout_ms) {
            IoOpOutcome::WouldBlock { timeout_ms } => SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Err(err)) => SyscallOutcome::Done(Err(err)),
            IoOpOutcome::Ready(Ok((stream_fd, is_bidi))) => {
                SyscallOutcome::Done(Ok((stream_fd, i64::from(is_bidi))))
            }
        }
    }

    fn sys_net_quic_send_datagram(&mut self, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [conn_fd, buf, count, mode] = args;
        if count < 0 || !matches!(mode, 0 | 1) || (mode == 1 && count % 5 != 0) {
            return Err(SysError::Einval);
        }
        let byte_len = if mode == 0 { count } else { count / 5 };
        if byte_len > MAX_QUIC_DATAGRAM_BYTES as i64 {
            return Err(SysError::Einval);
        }
        let trit_len = if mode == 0 {
            i128::from(count) * 9
        } else {
            i128::from(count)
        };
        if count > 0 {
            self.memory
                .check_range(i128::from(buf), trit_len, AccessKind::Read)
                .map_err(|_| SysError::Efault)?;
            if mode == 0 {
                self.memory.validate_byte_trytes_exclusive(buf, count)?;
            }
        }
        let byte_count = byte_len as usize;
        let raw = if byte_count == 0 {
            Vec::new()
        } else if mode == 0 {
            let mut bytes = Vec::with_capacity(byte_count);
            let memory = Self::exclusive(&mut self.memory);
            for i in 0..byte_count {
                let val = memory.read_int_exclusive_unchecked(buf + (i as i64) * 9, Width::W9);
                bytes.push(val as u8);
            }
            bytes
        } else {
            let mut trits = vec![0; byte_count * 5];
            Self::exclusive(&mut self.memory).read_trits_into_exclusive_unchecked(buf, &mut trits);
            trits
                .as_chunks::<5>()
                .0
                .iter()
                .copied()
                .map(core::pack_5trits)
                .collect()
        };
        let sent_bytes = self.host.net_quic_send_datagram(conn_fd, &raw)?;
        let sent_units = if mode == 0 {
            sent_bytes as i64
        } else {
            (sent_bytes * 5) as i64
        };
        Ok((sent_units, 0))
    }

    fn sys_net_quic_recv_datagram(&mut self, resp_addr: i64, args: [i64; 4]) -> SyscallOutcome {
        let [conn_fd, desc_addr, mode, timeout_ms] = args;
        if timeout_ms < -1 || !matches!(mode, 0 | 1) {
            return SyscallOutcome::Done(Err(SysError::Einval));
        }
        let [data_buf, data_cap] = match self.read_net_w27_block::<2>(desc_addr) {
            Ok(b) => b,
            Err(err) => return SyscallOutcome::Done(Err(err)),
        };
        if data_cap < 0 || (mode == 1 && data_cap % 5 != 0) {
            return SyscallOutcome::Done(Err(SysError::Einval));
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
        let cap = byte_cap.min(MAX_QUIC_DATAGRAM_BYTES as i64) as usize;
        let mut raw = vec![0u8; cap];
        let recv_bytes = match self
            .host
            .net_quic_recv_datagram(conn_fd, &mut raw, timeout_ms)
        {
            IoOpOutcome::WouldBlock { timeout_ms } => return SyscallOutcome::Wait { timeout_ms },
            IoOpOutcome::Ready(Ok(n)) => n,
            IoOpOutcome::Ready(Err(err)) => return SyscallOutcome::Done(Err(err)),
        };
        if recv_bytes > raw.len() {
            return SyscallOutcome::Done(Err(SysError::Eio));
        }
        if mode == 0 {
            self.write_trytes_slice(data_buf, data_cap, &raw[..recv_bytes]);
            SyscallOutcome::Done(Ok((recv_bytes as i64, 0)))
        } else {
            let mut trits = Vec::with_capacity(recv_bytes * 5);
            for &byte in &raw[..recv_bytes] {
                let Ok(block) = core::unpack_5trits(byte) else {
                    return SyscallOutcome::Done(Err(SysError::Eio));
                };
                trits.extend_from_slice(&block);
            }
            if !trits.is_empty() {
                Self::exclusive(&mut self.memory).write_trits_unchecked(data_buf, &trits);
            }
            SyscallOutcome::Done(Ok(((recv_bytes * 5) as i64, 0)))
        }
    }

    fn sys_net_quic_ctl(&mut self, resp_addr: i64, args: [i64; 4]) -> Result<(i64, i64), SysError> {
        let [fd, cmd, arg0, arg1] = args;
        match cmd {
            QUIC_CTL_SET_NONBLOCK => {
                if !matches!(arg0, -1..=1) {
                    return Err(SysError::Einval);
                }
            }
            QUIC_CTL_LOCAL_ADDR | QUIC_CTL_PEER_ADDR | QUIC_CTL_ALPN => {
                self.validate_write_trytes(arg0, arg1, resp_addr)?;
            }
            QUIC_CTL_CLOSE
            | QUIC_CTL_SET_READ_TIMEOUT
            | QUIC_CTL_SET_WRITE_TIMEOUT
            | QUIC_CTL_MAX_DATAGRAM_SIZE => {}
            _ => return Err(SysError::Einval),
        }
        match self.host.net_quic_ctl(fd, cmd, arg0, arg1)? {
            QuicCtlResult::Unit => Ok((0, 0)),
            QuicCtlResult::Value(v) => Ok((v, 0)),
            QuicCtlResult::Text(text) => {
                let bytes = text.as_bytes();
                let written = self.write_trytes_slice(arg0, arg1, bytes);
                Ok((written, bytes.len() as i64))
            }
        }
    }
}
