use btvm_tls::{TlsClientConfig, TlsError, TlsSession};

use crate::host::{IoOpOutcome, SysError};
use crate::net::normalize_dns_host;

use super::net::{StdTcpStream, map_net_io_error};

pub(super) fn map_tls_error(err: TlsError) -> SysError {
    match err {
        TlsError::InvalidServerName | TlsError::InvalidCertificate(_) => SysError::Einval,
        TlsError::Handshake(_) | TlsError::Protocol(_) => SysError::Etls,
        TlsError::Io(io_err) => map_net_io_error(io_err),
    }
}

pub(super) fn tls_upgrade_stream(
    config: &TlsClientConfig,
    stream: &mut StdTcpStream,
    server_name: &str,
) -> IoOpOutcome<()> {
    let norm = match normalize_dns_host(server_name) {
        Ok(n) => n,
        Err(err) => return IoOpOutcome::Ready(Err(err)),
    };
    if stream.shut_read || stream.shut_write || stream.peer_closed {
        return IoOpOutcome::Ready(Err(SysError::Econnreset));
    }
    if let Some(existing) = stream.tls.as_ref() {
        if !existing.is_handshaking() || existing.server_name() != norm {
            return IoOpOutcome::Ready(Err(SysError::Einval));
        }
    } else {
        match TlsSession::new(config, &norm) {
            Ok(session) => stream.tls = Some(Box::new(session)),
            Err(err) => return IoOpOutcome::Ready(Err(map_tls_error(err))),
        }
    }

    let timeout_ms = stream.read_timeout_ms;
    let nonblocking = stream.nonblocking;
    let res = stream
        .tls
        .as_mut()
        .expect("tls session initialized")
        .step_handshake(&mut stream.stream);
    match res {
        Ok(true) => IoOpOutcome::Ready(Ok(())),
        Ok(false) => {
            if nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock { timeout_ms }
            }
        }
        Err(err) => {
            let mapped = map_tls_error(err);
            if mapped == SysError::Etls {
                stream.tls = None;
                stream.peer_closed = true;
            }
            IoOpOutcome::Ready(Err(mapped))
        }
    }
}

pub(super) fn tls_read(stream: &mut StdTcpStream, buf: &mut [u8]) -> IoOpOutcome<usize> {
    if stream.shut_read || buf.is_empty() {
        return IoOpOutcome::Ready(Ok(0));
    }
    let timeout_ms = stream.read_timeout_ms;
    let nonblocking = stream.nonblocking;
    let Some(tls) = stream.tls.as_mut() else {
        return IoOpOutcome::Ready(Err(SysError::Ebadf));
    };
    if tls.is_handshaking() {
        return IoOpOutcome::Ready(Err(SysError::Einval));
    }
    match tls.read(&mut stream.stream, buf) {
        Ok(Some(0)) => {
            stream.peer_closed = true;
            IoOpOutcome::Ready(Ok(0))
        }
        Ok(Some(n)) => IoOpOutcome::Ready(Ok(n)),
        Ok(None) => {
            if nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock { timeout_ms }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_tls_error(err))),
    }
}

pub(super) fn tls_write(stream: &mut StdTcpStream, buf: &[u8]) -> IoOpOutcome<usize> {
    if stream.shut_write {
        return IoOpOutcome::Ready(Err(SysError::Econnreset));
    }
    if buf.is_empty() {
        return IoOpOutcome::Ready(Ok(0));
    }
    let timeout_ms = stream.write_timeout_ms;
    let nonblocking = stream.nonblocking;
    let Some(tls) = stream.tls.as_mut() else {
        return IoOpOutcome::Ready(Err(SysError::Ebadf));
    };
    if tls.is_handshaking() {
        return IoOpOutcome::Ready(Err(SysError::Einval));
    }
    match tls.write(&mut stream.stream, buf) {
        Ok(Some(n)) => IoOpOutcome::Ready(Ok(n)),
        Ok(None) => {
            if nonblocking {
                IoOpOutcome::Ready(Err(SysError::Eagain))
            } else {
                IoOpOutcome::WouldBlock { timeout_ms }
            }
        }
        Err(err) => IoOpOutcome::Ready(Err(map_tls_error(err))),
    }
}

pub(super) fn tls_poll_readable(stream: &mut StdTcpStream) -> bool {
    let Some(tls) = stream.tls.as_mut() else {
        return false;
    };
    !tls.is_handshaking() && matches!(tls.has_buffered_plaintext(), Ok(true))
}

pub(super) fn tls_close_notify(stream: &mut StdTcpStream) {
    if let Some(tls) = stream.tls.as_mut()
        && !tls.is_handshaking()
    {
        tls.send_close_notify(&mut stream.stream);
    }
}
