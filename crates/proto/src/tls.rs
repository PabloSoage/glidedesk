//! TLS as every glidedesk connection uses it: 1.3 only, 256-bit ciphers, and a key exchange
//! that holds against a quantum computer too.
//!
//! The key exchange is the hybrid X25519MLKEM768, OpenSSH's default as well
//! (`mlkem768x25519-sha256`): recorded traffic stays secret as long as either X25519 or
//! ML-KEM-768 holds. The keys of the UDP media travel inside, so they are covered by it.
//! Peers from before glidedesk 0.7 only know X25519 and still connect, but get no tunnels
//! ([`is_post_quantum`]). Signatures are classical (ECDSA): forging one takes a quantum
//! computer at the time of the connection, not later on a recording.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::crypto::aws_lc_rs::{self, cipher_suite, kx_group};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{NamedGroup, ServerConfig};

pub use rustls;

/// The algorithms, preferred first.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        cipher_suites: vec![
            cipher_suite::TLS13_AES_256_GCM_SHA384,
            cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        ],
        kx_groups: vec![
            kx_group::X25519MLKEM768,
            kx_group::X25519,
            kx_group::SECP384R1,
            kx_group::SECP256R1,
        ],
        ..aws_lc_rs::default_provider()
    })
}

/// Writes a private key: on Unix only its owner can read it, from the moment it exists (on
/// Windows it has the permissions of its folder, the user's own).
pub fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    // One that exists would keep its permissions, and be written to by whoever has it open.
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(data)
}

/// A server with this identity.
pub fn server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<ServerConfig>, rustls::Error> {
    Ok(Arc::new(
        ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(certs, key)?,
    ))
}

/// The negotiated algorithms, for the log and the user.
pub fn describe(conn: &rustls::CommonState) -> String {
    let kx = conn
        .negotiated_key_exchange_group()
        .map_or_else(|| "?".to_owned(), |g| format!("{:?}", g.name()));
    let suite = conn
        .negotiated_cipher_suite()
        .map_or_else(|| "?".to_owned(), |s| format!("{:?}", s.suite()));
    format!("{kx}, {suite}")
}

/// Whether the connection's keys came from a hybrid post-quantum exchange.
pub fn is_post_quantum(conn: &rustls::CommonState) -> bool {
    conn.negotiated_key_exchange_group()
        .is_some_and(|g| g.name() == NamedGroup::X25519MLKEM768)
}
