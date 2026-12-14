#![forbid(unsafe_code)]

use std::fmt;
use std::io;

mod config;
mod runtime;

pub use config::{QuicClientConfig, build_server_config};
pub use runtime::QuicRuntime;

#[derive(Debug)]
pub enum QuicError {
    InvalidInput(String),
    InvalidCertificate(String),
    Tls(String),
    ConnRefused,
    ConnReset(String),
    TimedOut,
    WouldBlock,
    Io(io::Error),
}

impl fmt::Display for QuicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid QUIC input: {msg}"),
            Self::InvalidCertificate(msg) => write!(f, "invalid QUIC certificate: {msg}"),
            Self::Tls(msg) => write!(f, "QUIC TLS error: {msg}"),
            Self::ConnRefused => write!(f, "QUIC connection refused"),
            Self::ConnReset(msg) => write!(f, "QUIC connection reset: {msg}"),
            Self::TimedOut => write!(f, "QUIC operation timed out"),
            Self::WouldBlock => write!(f, "QUIC operation would block"),
            Self::Io(err) => write!(f, "QUIC I/O error: {err}"),
        }
    }
}

impl std::error::Error for QuicError {}

impl From<io::Error> for QuicError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug)]
pub enum QuicPoll<T> {
    Ready(Result<T, QuicError>),
    Pending,
}
