#![forbid(unsafe_code)]

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;
use rustls_pki_types::{CertificateDer, ServerName};

#[derive(Debug)]
pub enum TlsError {
    InvalidServerName,
    InvalidCertificate(String),
    Handshake(String),
    Protocol(String),
    Io(io::Error),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerName => write!(f, "invalid TLS server name"),
            Self::InvalidCertificate(msg) => write!(f, "invalid TLS certificate: {msg}"),
            Self::Handshake(msg) => write!(f, "TLS handshake failed: {msg}"),
            Self::Protocol(msg) => write!(f, "TLS protocol error: {msg}"),
            Self::Io(err) => write!(f, "TLS I/O error: {err}"),
        }
    }
}

impl std::error::Error for TlsError {}

impl From<io::Error> for TlsError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Clone)]
pub struct TlsClientConfig {
    inner: Arc<ClientConfig>,
}

static DEFAULT_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

fn build_root_store(extra_ders: &[Vec<u8>]) -> Result<rustls::RootCertStore, TlsError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    for der in extra_ders {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|err| TlsError::InvalidCertificate(err.to_string()))?;
    }
    Ok(roots)
}

fn build_client_config(extra_ders: &[Vec<u8>]) -> Result<ClientConfig, TlsError> {
    let roots = build_root_store(extra_ders)?;
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| TlsError::Protocol(err.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

impl TlsClientConfig {
    pub fn default_shared() -> Self {
        let arc = DEFAULT_CONFIG.get_or_init(|| {
            Arc::new(build_client_config(&[]).expect("default rustls client config builds"))
        });
        Self {
            inner: Arc::clone(arc),
        }
    }

    pub fn with_extra_root_ders(extra_ders: &[Vec<u8>]) -> Result<Self, TlsError> {
        Ok(Self {
            inner: Arc::new(build_client_config(extra_ders)?),
        })
    }
}

pub struct TlsSession {
    sni: String,
    conn: rustls::ClientConnection,
    handshaked: bool,
}

impl TlsSession {
    pub fn new(config: &TlsClientConfig, server_name: &str) -> Result<Self, TlsError> {
        let sni = ServerName::try_from(server_name.to_string())
            .map_err(|_| TlsError::InvalidServerName)?;
        let conn = rustls::ClientConnection::new(Arc::clone(&config.inner), sni)
            .map_err(|err| TlsError::Handshake(err.to_string()))?;
        Ok(Self {
            sni: server_name.to_string(),
            conn,
            handshaked: false,
        })
    }

    pub fn server_name(&self) -> &str {
        &self.sni
    }

    pub fn is_handshaking(&self) -> bool {
        !self.handshaked && self.conn.is_handshaking()
    }

    fn flush_writes_strict(&mut self, stream: &mut TcpStream) -> Result<bool, TlsError> {
        while self.conn.wants_write() {
            match self.conn.write_tls(stream) {
                Ok(0) => {
                    return Err(TlsError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "TLS write_tls returned 0",
                    )));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) => return Err(TlsError::Io(err)),
            }
        }
        Ok(true)
    }

    pub fn flush_pending(&mut self, stream: &mut TcpStream) -> Result<(), TlsError> {
        while self.conn.wants_write() {
            match self.conn.write_tls(stream) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(TlsError::Io(err)),
            }
        }
        Ok(())
    }

    pub fn step_handshake(&mut self, stream: &mut TcpStream) -> Result<bool, TlsError> {
        loop {
            if !self.flush_writes_strict(stream)? {
                return Ok(false);
            }
            if !self.conn.is_handshaking() {
                self.handshaked = true;
                return Ok(true);
            }
            if !self.conn.wants_read() {
                return Ok(false);
            }
            match self.conn.read_tls(stream) {
                Ok(0) => {
                    return Err(TlsError::Handshake(
                        "unexpected EOF during TLS handshake".to_string(),
                    ));
                }
                Ok(_) => {
                    self.conn
                        .process_new_packets()
                        .map_err(|err| TlsError::Handshake(err.to_string()))?;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) => return Err(TlsError::Io(err)),
            }
        }
    }

    pub fn read(
        &mut self,
        stream: &mut TcpStream,
        buf: &mut [u8],
    ) -> Result<Option<usize>, TlsError> {
        if buf.is_empty() {
            return Ok(Some(0));
        }
        match self.conn.reader().read(buf) {
            Ok(n) => return Ok(Some(n)),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(TlsError::Io(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "TLS peer closed without close_notify",
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(TlsError::Io(err)),
        }

        let _ = self.flush_pending(stream);

        loop {
            match self.conn.read_tls(stream) {
                Ok(0) => {
                    let state = self
                        .conn
                        .process_new_packets()
                        .map_err(|err| TlsError::Protocol(err.to_string()))?;
                    if state.plaintext_bytes_to_read() > 0 {
                        match self.conn.reader().read(buf) {
                            Ok(n) => return Ok(Some(n)),
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                            Err(err) => return Err(TlsError::Io(err)),
                        }
                    }
                    if state.peer_has_closed() {
                        return Ok(Some(0));
                    }
                    return Err(TlsError::Io(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "TLS peer closed stream unexpectedly",
                    )));
                }
                Ok(_) => {
                    let _state = self
                        .conn
                        .process_new_packets()
                        .map_err(|err| TlsError::Protocol(err.to_string()))?;
                    let _ = self.flush_pending(stream);
                    match self.conn.reader().read(buf) {
                        Ok(n) => return Ok(Some(n)),
                        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                            return Err(TlsError::Io(io::Error::new(
                                io::ErrorKind::ConnectionReset,
                                "TLS peer closed without close_notify",
                            )));
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(err) => return Err(TlsError::Io(err)),
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) => return Err(TlsError::Io(err)),
            }
        }
    }

    pub fn write(&mut self, stream: &mut TcpStream, buf: &[u8]) -> Result<Option<usize>, TlsError> {
        if buf.is_empty() {
            return Ok(Some(0));
        }
        // Flush any pre-existing encrypted bytes before accepting new plaintext so
        // WouldBlock never leaves this call ambiguous across VM syscall retries.
        if !self.flush_writes_strict(stream)? {
            return Ok(None);
        }
        let written = self.conn.writer().write(buf).map_err(TlsError::Io)?;
        let _ = self.flush_pending(stream);
        Ok(Some(written))
    }

    pub fn has_buffered_plaintext(&mut self) -> Result<bool, TlsError> {
        let state = self
            .conn
            .process_new_packets()
            .map_err(|err| TlsError::Protocol(err.to_string()))?;
        Ok(state.plaintext_bytes_to_read() > 0)
    }

    pub fn send_close_notify(&mut self, stream: &mut TcpStream) {
        self.conn.send_close_notify();
        let _ = self.flush_pending(stream);
    }
}
