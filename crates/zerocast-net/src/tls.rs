use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Once},
    time::Duration,
};

use directories::ProjectDirs;
use zerocast_protocol::{ALPN_PROTOCOL, cert_fingerprint_sha256};
use parking_lot::{Mutex, RwLock};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};

use crate::NetError;

static INIT_CRYPTO: Once = Once::new();

#[allow(deprecated)]
fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Ensures the ring-backed `rustls` crypto provider is installed once per process.
pub fn ensure_crypto_provider() {
    INIT_CRYPTO.call_once(|| {
        let _ = ring_provider().install_default();
    });
}

/// Persistent Ed25519 self-signed X.509 identity for a ZeroCast Server.
#[derive(Clone)]
pub struct ServerIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: [u8; 32],
}

impl ServerIdentity {
    /// Generates a fresh Ed25519 self-signed certificate bound to `server_name`.
    pub fn generate(server_name: &str) -> Result<Self, NetError> {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519)
            .map_err(|e| NetError::Tls(format!("ed25519 keygen failed: {e}")))?;

        let mut sans = vec!["zerocast.local".to_string()];
        if !server_name.is_empty() && server_name != "zerocast.local" {
            sans.push(server_name.to_string());
        }

        let mut params = CertificateParams::new(sans)
            .map_err(|e| NetError::Tls(format!("cert params error: {e}")))?;
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            if server_name.is_empty() {
                "ZeroCast Server"
            } else {
                server_name
            },
        );

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| NetError::Tls(format!("self-sign error: {e}")))?;

        let cert_der = cert.der().to_vec();
        let key_der = key_pair.serialize_der();
        let fingerprint = cert_fingerprint_sha256(&cert_der);

        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
        })
    }

    /// Loads `server_cert.der` + `server_key.der` from `dir`, or generates and persists them on first run.
    pub fn load_or_create(dir: &Path, server_name: &str) -> Result<Self, NetError> {
        fs::create_dir_all(dir)?;
        let cert_path = dir.join("server_cert.der");
        let key_path = dir.join("server_key.der");

        if cert_path.exists() && key_path.exists() {
            let cert_der = fs::read(&cert_path)?;
            let key_der = fs::read(&key_path)?;
            let fingerprint = cert_fingerprint_sha256(&cert_der);
            return Ok(Self {
                cert_der,
                key_der,
                fingerprint,
            });
        }

        let identity = Self::generate(server_name)?;
        fs::write(&cert_path, &identity.cert_der)?;
        fs::write(&key_path, &identity.key_der)?;
        Ok(identity)
    }

    /// Returns the OS-standard ZeroCast config directory (`%AppData%\ZeroCast\ZeroCast\config` on Windows).
    pub fn default_config_dir() -> Result<PathBuf, NetError> {
        let dirs = ProjectDirs::from("com", "ZeroCast", "ZeroCast").ok_or_else(|| {
            NetError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "could not resolve user config directory",
            ))
        })?;
        Ok(dirs.config_dir().to_path_buf())
    }
}

/// Trust-On-First-Use (TOFU) server certificate fingerprint store.
#[derive(Debug, Clone)]
pub struct TofuStore {
    entries: Arc<RwLock<HashMap<String, String>>>,
    backing_path: Option<PathBuf>,
}

impl TofuStore {
    /// Creates an ephemeral in-memory store (useful for unit/integration tests).
    pub fn in_memory() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            backing_path: None,
        }
    }

    /// Loads or initializes `known_servers.json` at `path`.
    pub fn open(path: PathBuf) -> Result<Self, NetError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let map = if path.exists() {
            let bytes = fs::read(&path)?;
            serde_json::from_slice(&bytes).unwrap_or_default()
        } else {
            HashMap::new()
        };
        Ok(Self {
            entries: Arc::new(RwLock::new(map)),
            backing_path: Some(path),
        })
    }

    pub fn get(&self, server_key: &str) -> Option<String> {
        self.entries.read().get(server_key).cloned()
    }

    pub fn pin(&self, server_key: impl Into<String>, fingerprint_hex: String) -> Result<(), NetError> {
        let key = server_key.into();
        {
            let mut guard = self.entries.write();
            guard.insert(key, fingerprint_hex);
        }
        if let Some(path) = &self.backing_path {
            let snapshot = self.entries.read().clone();
            let json = serde_json::to_vec_pretty(&snapshot)
                .map_err(|e| NetError::Tls(format!("known_servers serialize failed: {e}")))?;
            fs::write(path, json)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) enum CertRejectReason {
    Mismatch { expected: String, actual: String },
    Untrusted { actual: String },
}

/// Custom `rustls` server certificate verifier implementing TOFU pinning by SHA-256 fingerprint.
#[derive(Debug)]
pub struct TofuCertVerifier {
    server_key: String,
    store: TofuStore,
    auto_trust_on_first_use: bool,
    supported_algs: WebPkiSupportedAlgorithms,
    last_rejection: Arc<Mutex<Option<CertRejectReason>>>,
}

impl TofuCertVerifier {
    pub fn new(server_key: impl Into<String>, store: TofuStore, auto_trust_on_first_use: bool) -> Self {
        ensure_crypto_provider();
        let supported_algs = ring_provider().signature_verification_algorithms;
        Self {
            server_key: server_key.into(),
            store,
            auto_trust_on_first_use,
            supported_algs,
            last_rejection: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn take_rejection(&self) -> Option<CertRejectReason> {
        self.last_rejection.lock().take()
    }
}

impl ServerCertVerifier for TofuCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual_fp = hex::encode(cert_fingerprint_sha256(end_entity.as_ref()));

        if let Some(expected_fp) = self.store.get(&self.server_key) {
            if expected_fp == actual_fp {
                return Ok(ServerCertVerified::assertion());
            }
            *self.last_rejection.lock() = Some(CertRejectReason::Mismatch {
                expected: expected_fp.clone(),
                actual: actual_fp.clone(),
            });
            return Err(rustls::Error::General(format!(
                "TOFU fingerprint mismatch for {}: expected {}, got {}",
                self.server_key, expected_fp, actual_fp
            )));
        }

        if self.auto_trust_on_first_use {
            if let Err(err) = self.store.pin(&self.server_key, actual_fp) {
                return Err(rustls::Error::General(format!(
                    "failed to persist TOFU fingerprint: {err}"
                )));
            }
            return Ok(ServerCertVerified::assertion());
        }

        *self.last_rejection.lock() = Some(CertRejectReason::Untrusted {
            actual: actual_fp.clone(),
        });
        Err(rustls::Error::General(format!(
            "untrusted server {} ({})",
            self.server_key, actual_fp
        )))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// Builds a TLS 1.3 `quinn::ServerConfig` using the server's Ed25519 certificate.
pub fn build_server_config(identity: &ServerIdentity) -> Result<quinn::ServerConfig, NetError> {
    ensure_crypto_provider();

    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));

    let mut tls_config = rustls::ServerConfig::builder_with_provider(Arc::new(ring_provider()))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|e| NetError::Tls(e.to_string()))?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .map_err(|e| NetError::Tls(e.to_string()))?;

    tls_config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls_config)
        .map_err(|e| NetError::Tls(e.to_string()))?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("valid idle timeout"),
    ));
    server_config.transport_config(Arc::new(transport));

    Ok(server_config)
}

/// Builds a TLS 1.3 `quinn::ClientConfig` backed by a TOFU certificate verifier.
pub fn build_client_config(verifier: Arc<TofuCertVerifier>) -> Result<quinn::ClientConfig, NetError> {
    ensure_crypto_provider();

    let mut tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(ring_provider()))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|e| NetError::Tls(e.to_string()))?
    .dangerous()
    .with_custom_certificate_verifier(verifier)
    .with_no_client_auth();

    tls_config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)
        .map_err(|e| NetError::Tls(e.to_string()))?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_tls));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("valid idle timeout"),
    ));
    client_config.transport_config(Arc::new(transport));

    Ok(client_config)
}
