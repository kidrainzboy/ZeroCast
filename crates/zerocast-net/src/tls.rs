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

use crate::{
    NetError,
    secrets::{atomic_write_file, atomic_write_restricted_file, with_file_lock},
};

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
        atomic_write_restricted_file(&key_path, &identity.key_der, false)?;
        atomic_write_file(&cert_path, &identity.cert_der)?;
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

    fn read_disk_map(path: &Path) -> Result<HashMap<String, String>, NetError> {
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let bytes = fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(|e| {
            NetError::Tls(format!(
                "corrupted known_servers.json at {}: {e}",
                path.display()
            ))
        })
    }

    fn lock_path(path: &Path) -> PathBuf {
        let mut s = path.as_os_str().to_os_string();
        s.push(".lock");
        PathBuf::from(s)
    }

    /// Loads or initializes `known_servers.json` at `path`.
    /// Fails closed if the file exists and contains invalid JSON (never wipes existing pins).
    pub fn open(path: PathBuf) -> Result<Self, NetError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let map = Self::read_disk_map(&path)?;
        Ok(Self {
            entries: Arc::new(RwLock::new(map)),
            backing_path: Some(path),
        })
    }

    pub fn get(&self, server_key: &str) -> Result<Option<String>, NetError> {
        if let Some(path) = self.backing_path.as_ref() {
            let disk = Self::read_disk_map(path)?;
            let found = disk.get(server_key).cloned();
            *self.entries.write() = disk;
            return Ok(found);
        }
        Ok(self.entries.read().get(server_key).cloned())
    }

    /// Atomically checks whether `server_key` is already pinned to a different fingerprint,
    /// and otherwise persists `actual_fp` under a cross-process file lock.
    pub fn check_or_pin(&self, server_key: &str, actual_fp: &str) -> Result<(), NetError> {
        let mut guard = self.entries.write();
        if let Some(path) = &self.backing_path {
            let lock_path = Self::lock_path(path);
            with_file_lock(&lock_path, || {
                let mut disk = Self::read_disk_map(path)?;
                if let Some(expected) = disk.get(server_key) {
                    let expected_owned = expected.clone();
                    *guard = disk;
                    if expected_owned != actual_fp {
                        return Err(NetError::CertFingerprintMismatch {
                            server_key: server_key.to_string(),
                            expected: expected_owned,
                            actual: actual_fp.to_string(),
                        });
                    }
                    return Ok(());
                }
                disk.insert(server_key.to_string(), actual_fp.to_string());
                let json = serde_json::to_vec_pretty(&disk)
                    .map_err(|e| NetError::Tls(format!("known_servers serialize failed: {e}")))?;
                atomic_write_file(path, &json)?;
                *guard = disk;
                Ok(())
            })
        } else {
            if let Some(expected) = guard.get(server_key) {
                if expected != actual_fp {
                    return Err(NetError::CertFingerprintMismatch {
                        server_key: server_key.to_string(),
                        expected: expected.clone(),
                        actual: actual_fp.to_string(),
                    });
                }
                return Ok(());
            }
            guard.insert(server_key.to_string(), actual_fp.to_string());
            Ok(())
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum CertRejectReason {
    Mismatch { expected: String, actual: String },
    Untrusted { actual: String },
    StoreError(String),
}

/// Custom `rustls` server certificate verifier implementing TOFU pinning by SHA-256 fingerprint.
#[derive(Debug)]
pub struct TofuCertVerifier {
    server_key: String,
    store: TofuStore,
    auto_trust_on_first_use: bool,
    supported_algs: WebPkiSupportedAlgorithms,
    last_rejection: Arc<Mutex<Option<CertRejectReason>>>,
    pending_pin: Arc<Mutex<Option<String>>>,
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
            pending_pin: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn take_rejection(&self) -> Option<CertRejectReason> {
        self.last_rejection.lock().take()
    }

    pub(crate) fn take_pending_pin(&self) -> Option<String> {
        self.pending_pin.lock().take()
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

        let expected_opt = match self.store.get(&self.server_key) {
            Ok(opt) => opt,
            Err(err) => {
                let msg = err.to_string();
                *self.last_rejection.lock() = Some(CertRejectReason::StoreError(msg.clone()));
                return Err(rustls::Error::General(msg));
            }
        };
        if let Some(expected_fp) = expected_opt {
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
            // Defer pinning until after mutual PSK authentication completes.
            *self.pending_pin.lock() = Some(actual_fp);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tofu_store_atomic_persistence_and_corrupt_file_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("known_servers.json");

        let s1 = TofuStore::open(path.clone()).unwrap();
        s1.check_or_pin("srv-a", "fp-a1").unwrap();

        // Separate handle sees persisted pin and rejects mismatch without overwriting.
        let s2 = TofuStore::open(path.clone()).unwrap();
        assert_eq!(s2.get("srv-a").unwrap().as_deref(), Some("fp-a1"));
        let mismatch = s2.check_or_pin("srv-a", "fp-evil").unwrap_err();
        assert!(matches!(mismatch, NetError::CertFingerprintMismatch { .. }));
        assert_eq!(s2.get("srv-a").unwrap().as_deref(), Some("fp-a1"));

        // Sibling pin merges instead of clobbering srv-a.
        s2.check_or_pin("srv-b", "fp-b1").unwrap();
        assert_eq!(s1.get("srv-b").unwrap().as_deref(), Some("fp-b1"));
        assert_eq!(s1.get("srv-a").unwrap().as_deref(), Some("fp-a1"));

        // Deleting a pin on disk must not be resurrected by a subsequent check_or_pin.
        let mut on_disk: HashMap<String, String> =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        on_disk.remove("srv-a");
        fs::write(&path, serde_json::to_vec_pretty(&on_disk).unwrap()).unwrap();
        s1.check_or_pin("srv-c", "fp-c1").unwrap();
        assert_eq!(s1.get("srv-a").unwrap(), None);
        assert_eq!(s1.get("srv-b").unwrap().as_deref(), Some("fp-b1"));
        assert_eq!(s1.get("srv-c").unwrap().as_deref(), Some("fp-c1"));

        // Corrupt JSON fails closed and preserves the original bytes on disk.
        let bad = b"{not-valid-json";
        fs::write(&path, bad).unwrap();
        assert!(TofuStore::open(path.clone()).is_err());
        assert!(s1.get("srv-b").is_err());
        assert!(s1.check_or_pin("srv-d", "fp-d1").is_err());
        assert_eq!(fs::read(&path).unwrap(), bad);
    }

    #[test]
    fn server_identity_load_or_create_persists_atomically_and_reloads() {
        let tmp = tempfile::tempdir().unwrap();
        let id1 = ServerIdentity::load_or_create(tmp.path(), "test-host").unwrap();
        assert!(tmp.path().join("server_cert.der").exists());
        assert!(tmp.path().join("server_key.der").exists());
        let id2 = ServerIdentity::load_or_create(tmp.path(), "test-host").unwrap();
        assert_eq!(id1.fingerprint, id2.fingerprint);
        assert_eq!(id1.key_der, id2.key_der);
    }
}
