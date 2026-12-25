//! Who may connect to the phone server: its TLS identity, created on first use as the host
//! does (`crates/host/src/rdp.rs`, `ensure_identity`), and the user name and password set in
//! the app. The pauses after failed logins are `glidedesk_proto::limit`'s.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The certificate and key in `dir` (`cert.pem`, `key.pem`), created there if missing; and
/// the certificate's SHA-256 fingerprint, which clients show before trusting it.
pub fn identity(dir: &Path) -> Result<(Arc<rustls::ServerConfig>, [u8; 32])> {
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    if !cert.exists() || !key.exists() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let ck = rcgen::generate_simple_self_signed(vec!["glidedesk".to_owned()])?;
        std::fs::write(&cert, ck.cert.pem()).context("writing cert.pem")?;
        // The app's files are private to it already; the key more so.
        glidedesk_proto::tls::write_private(&key, ck.signing_key.serialize_pem().as_bytes())
            .context("writing key.pem")?;
        tracing::info!(path = %cert.display(), "Created a self-signed certificate");
    }
    let cert_pem = std::fs::read(&cert).context("reading cert.pem")?;
    let key_pem = std::fs::read(&key).context("reading key.pem")?;
    let certs = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("reading cert.pem: {e:?}"))?;
    let first = certs.first().context("cert.pem has no certificate")?;
    let fingerprint: [u8; 32] = Sha256::digest(first.as_ref()).into();
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|e| anyhow::anyhow!("reading key.pem: {e:?}"))?;
    Ok((
        glidedesk_proto::tls::server_config(certs, key)?,
        fingerprint,
    ))
}

/// The login matches the expected one. Both sides are hashed first, so the comparison
/// takes the same time whatever the lengths and contents.
pub fn credentials_match(
    expected_user: &str,
    expected_pass: &str,
    user: &str,
    pass: &str,
) -> bool {
    let h = |s: &str| Sha256::digest(s.as_bytes());
    let u = h(expected_user).as_slice().ct_eq(h(user).as_slice());
    let p = h(expected_pass).as_slice().ct_eq(h(pass).as_slice());
    bool::from(u & p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials() {
        assert!(credentials_match("phone", "secret", "phone", "secret"));
        assert!(!credentials_match("phone", "secret", "phone", "secret!"));
        assert!(!credentials_match("phone", "secret", "other", "secret"));
        assert!(!credentials_match("phone", "secret", "", ""));
    }

    #[test]
    fn identity_is_created_once() {
        let dir = std::env::temp_dir().join(format!("glidedesk-id-test-{}", std::process::id()));
        let (_, a) = identity(&dir).unwrap();
        let (_, b) = identity(&dir).unwrap();
        assert_eq!(a, b);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
