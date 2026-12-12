//! A PEM `Tls` loads with the crypto provider the process installed as rustls's default. A test
//! binary of its own, since the process default is set once per process and `tests/tls.rs` loads
//! with none installed.

use std::sync::Arc;

use ulo_net::Tls;
use ulo_net::rustls::crypto::{CryptoProvider, ring};
use ulo_test_certs::localhost;

/// `ring` narrowed to one TLS 1.3 suite, so a configuration built with it is told apart from one
/// built with `ring` as it ships.
#[allow(deprecated)]
fn narrowed() -> CryptoProvider {
    CryptoProvider { cipher_suites: vec![ring::cipher_suite::TLS13_AES_128_GCM_SHA256], ..ring::default_provider() }
}

#[test]
fn a_pem_tls_loads_with_the_installed_default_provider() {
    narrowed().install_default().expect("no provider was installed before this test");
    let installed = CryptoProvider::get_default().expect("the provider just installed");

    let cert = localhost();
    let config = Tls::from_pem(cert.cert_pem(), cert.key_pem()).load(&[b"h2"]).expect("the pair loads");
    assert!(Arc::ptr_eq(config.crypto_provider(), installed), "the configuration was built with another provider");
}
