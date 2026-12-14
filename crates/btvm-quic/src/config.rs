use std::sync::{Arc, OnceLock};
use std::time::Duration;

use quinn_proto::crypto::rustls::{
    QuicClientConfig as QuinnRustlsClient, QuicServerConfig as QuinnRustlsServer,
};
use quinn_proto::{ClientConfig, ServerConfig, TransportConfig};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::QuicError;

static DEFAULT_ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();

fn base_root_store() -> Arc<rustls::RootCertStore> {
    let arc = DEFAULT_ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        Arc::new(roots)
    });
    Arc::clone(arc)
}

pub(crate) fn shared_transport_config() -> Arc<TransportConfig> {
    let mut cfg = TransportConfig::default();
    cfg.enable_segmentation_offload(false);
    cfg.max_concurrent_bidi_streams(128u32.into());
    cfg.max_concurrent_uni_streams(128u32.into());
    cfg.datagram_receive_buffer_size(Some(1024 * 1024));
    cfg.datagram_send_buffer_size(1024 * 1024);
    cfg.keep_alive_interval(Some(Duration::from_secs(10)));
    Arc::new(cfg)
}

#[derive(Clone)]
pub struct QuicClientConfig {
    roots: Arc<rustls::RootCertStore>,
    transport: Arc<TransportConfig>,
}

impl QuicClientConfig {
    pub fn default_shared() -> Self {
        Self {
            roots: base_root_store(),
            transport: shared_transport_config(),
        }
    }

    pub fn with_extra_root_ders(extra_ders: &[Vec<u8>]) -> Result<Self, QuicError> {
        let mut roots = (*base_root_store()).clone();
        for der in extra_ders {
            roots
                .add(CertificateDer::from(der.clone()))
                .map_err(|err| QuicError::InvalidCertificate(err.to_string()))?;
        }
        Ok(Self {
            roots: Arc::new(roots),
            transport: shared_transport_config(),
        })
    }

    pub(crate) fn build_client_config(
        &self,
        alpns: Vec<Vec<u8>>,
    ) -> Result<ClientConfig, QuicError> {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|err| QuicError::Tls(err.to_string()))?
            .with_root_certificates(Arc::clone(&self.roots))
            .with_no_client_auth();
        tls_cfg.enable_early_data = true;
        tls_cfg.alpn_protocols = alpns;

        let quic_crypto =
            QuinnRustlsClient::try_from(tls_cfg).map_err(|err| QuicError::Tls(err.to_string()))?;
        let mut client_cfg = ClientConfig::new(Arc::new(quic_crypto));
        client_cfg.transport_config(Arc::clone(&self.transport));
        Ok(client_cfg)
    }
}

pub fn build_server_config(
    cert_der: &[u8],
    key_der: &[u8],
    alpns: Vec<Vec<u8>>,
) -> Result<ServerConfig, QuicError> {
    if cert_der.is_empty() || key_der.is_empty() {
        return Err(QuicError::InvalidCertificate(
            "certificate DER and private key DER must be non-empty".to_string(),
        ));
    }
    let certs = vec![CertificateDer::from(cert_der.to_vec())];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der.to_vec()));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| QuicError::Tls(err.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| QuicError::InvalidCertificate(err.to_string()))?;
    tls_cfg.max_early_data_size = u32::MAX;
    tls_cfg.alpn_protocols = alpns;

    let quic_crypto =
        QuinnRustlsServer::try_from(tls_cfg).map_err(|err| QuicError::Tls(err.to_string()))?;
    let mut srv_cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));
    srv_cfg.transport = shared_transport_config();
    Ok(srv_cfg)
}
