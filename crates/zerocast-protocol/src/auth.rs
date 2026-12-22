use argon2::{Algorithm, Argon2, Params, Version};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{ClientRole, ProtocolError};

/// TLS 1.3 `export_keying_material` label for deriving UDP AEAD keys.
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-zerocast-udp-v1";
/// TLS 1.3 `export_keying_material` label for binding PSK authentication to the TLS session.
pub const AUTH_BINDING_EXPORTER_LABEL: &[u8] = b"EXPORTER-zerocast-auth-binding-v1";
/// Domain separator for client PSK challenge-response HMACs.
pub const AUTH_DOMAIN_SEP: &[u8] = b"zerocast-auth-v1";
/// Domain separator for server mutual-authentication HMACs.
pub const AUTH_SERVER_DOMAIN_SEP: &[u8] = b"zerocast-auth-server-v1";

type HmacSha256 = Hmac<Sha256>;

/// Directional 256-bit AEAD keys derived from QUIC TLS 1.3 exporter keying material.
#[derive(Clone, PartialEq, Eq)]
pub struct UdpSessionKeys {
    pub server_to_client_key: [u8; 32],
    pub client_to_server_key: [u8; 32],
}

impl std::fmt::Debug for UdpSessionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UdpSessionKeys")
            .field("server_to_client_key", &"[REDACTED]")
            .field("client_to_server_key", &"[REDACTED]")
            .finish()
    }
}

impl UdpSessionKeys {
    /// Splits 64 bytes of TLS 1.3 exporter keying material into directional keys.
    pub fn from_exporter_material(material: &[u8; 64]) -> Self {
        let mut server_to_client_key = [0u8; 32];
        let mut client_to_server_key = [0u8; 32];
        server_to_client_key.copy_from_slice(&material[..32]);
        client_to_server_key.copy_from_slice(&material[32..]);
        Self {
            server_to_client_key,
            client_to_server_key,
        }
    }
}

/// Derives a 32-byte PSK key from the server password and per-challenge salt using Argon2id.
pub fn derive_psk_key(password: &str, salt: &[u8; 16]) -> Result<[u8; 32], ProtocolError> {
    let params = Params::new(19_456, 2, 1, Some(32))
        .map_err(|e| ProtocolError::CryptoError(e.to_string()))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut out)
        .map_err(|e| ProtocolError::CryptoError(e.to_string()))?;
    Ok(out)
}

/// Computes the client HMAC-SHA256 authentication proof bound to nonces, role, and TLS channel binding.
pub fn compute_auth_hmac(
    psk_key: &[u8; 32],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    role: ClientRole,
    channel_binding: &[u8; 32],
) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(psk_key).expect("HMAC accepts 32-byte key");
    mac.update(AUTH_DOMAIN_SEP);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.update(&[role.as_u8()]);
    mac.update(channel_binding);
    mac.finalize().into_bytes().into()
}

/// Verifies a client's HMAC proof in constant time.
pub fn verify_auth_hmac(
    psk_key: &[u8; 32],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    role: ClientRole,
    channel_binding: &[u8; 32],
    proof: &[u8; 32],
) -> bool {
    let expected = compute_auth_hmac(psk_key, client_nonce, server_nonce, role, channel_binding);
    bool::from(expected.ct_eq(proof))
}

/// Computes the server HMAC-SHA256 mutual-authentication proof bound to nonces, role, TLS channel binding, and session IDs.
pub fn compute_server_auth_hmac(
    psk_key: &[u8; 32],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    role: ClientRole,
    channel_binding: &[u8; 32],
    session_id: &[u8; 16],
    session_token: u32,
) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(psk_key).expect("HMAC accepts 32-byte key");
    mac.update(AUTH_SERVER_DOMAIN_SEP);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.update(&[role.as_u8()]);
    mac.update(channel_binding);
    mac.update(session_id);
    mac.update(&session_token.to_be_bytes());
    mac.finalize().into_bytes().into()
}

/// Verifies a server's mutual-authentication HMAC proof in constant time.
#[allow(clippy::too_many_arguments)]
pub fn verify_server_auth_hmac(
    psk_key: &[u8; 32],
    client_nonce: &[u8; 32],
    server_nonce: &[u8; 32],
    role: ClientRole,
    channel_binding: &[u8; 32],
    session_id: &[u8; 16],
    session_token: u32,
    proof: &[u8; 32],
) -> bool {
    let expected = compute_server_auth_hmac(
        psk_key,
        client_nonce,
        server_nonce,
        role,
        channel_binding,
        session_id,
        session_token,
    );
    bool::from(expected.ct_eq(proof))
}

/// Computes the full SHA-256 fingerprint of a DER-encoded X.509 certificate.
pub fn cert_fingerprint_sha256(cert_der: &[u8]) -> [u8; 32] {
    Sha256::digest(cert_der).into()
}

/// Returns the 16-character lowercase hex prefix (first 8 bytes) advertised in mDNS TXT records.
pub fn cert_fingerprint_prefix_hex(cert_der: &[u8]) -> String {
    let full = cert_fingerprint_sha256(cert_der);
    hex::encode(&full[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psk_and_hmac_verification() {
        let salt = [7u8; 16];
        let c_nonce = [1u8; 32];
        let s_nonce = [2u8; 32];
        let cb = [3u8; 32];
        let cb_wrong = [4u8; 32];
        let session_id = [5u8; 16];
        let session_token = 0x1234_5678u32;
        let key_ok = derive_psk_key("super-secret", &salt).unwrap();
        let key_bad = derive_psk_key("wrong-secret", &salt).unwrap();

        let proof = compute_auth_hmac(&key_ok, &c_nonce, &s_nonce, ClientRole::Control, &cb);
        assert!(verify_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &proof
        ));
        assert!(!verify_auth_hmac(
            &key_bad,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &proof
        ));
        assert!(!verify_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::ObsViewOnly,
            &cb,
            &proof
        ));
        assert!(!verify_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb_wrong,
            &proof
        ));

        let server_proof = compute_server_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &session_id,
            session_token,
        );
        assert!(verify_server_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &session_id,
            session_token,
            &server_proof
        ));
        // Domain separation: client HMAC must not verify as server HMAC.
        assert!(!verify_server_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &session_id,
            session_token,
            &proof
        ));
        assert!(!verify_server_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb_wrong,
            &session_id,
            session_token,
            &server_proof
        ));
        assert!(!verify_server_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &[9u8; 16],
            session_token,
            &server_proof
        ));
        assert!(!verify_server_auth_hmac(
            &key_ok,
            &c_nonce,
            &s_nonce,
            ClientRole::Control,
            &cb,
            &session_id,
            session_token + 1,
            &server_proof
        ));
    }
}
