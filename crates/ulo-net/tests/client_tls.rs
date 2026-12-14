//! `ClientTls::load` answers a rustls `ClientConfig` offering the transport's ALPN protocols and
//! trusting the roots the value names, which verifies a server loaded through `Tls`. The two
//! rustls connections exchange their records through plain buffers, so no runtime is involved. No
//! test here installs a process-default crypto provider.
//!
//! The certificate is `ulo-test-certs`' self-signed one for `localhost`, made when the tests run.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ulo_net::rustls::pki_types::ServerName;
use ulo_net::rustls::{self, ClientConfig, ClientConnection, ServerConnection};
use ulo_net::{CertificateCause, ClientTls, Tls, TlsError};
use ulo_test_certs::{Certified, localhost};

/// A handshake between a client under `client` and a server holding `localhost()`'s certificate,
/// verified as `localhost`, run to its end or to the first error either side reports.
fn handshake(client: Arc<ClientConfig>) -> Result<Option<Vec<u8>>, rustls::Error> {
    let cert = localhost();
    let server = Tls::from_pem(cert.cert_pem(), cert.key_pem()).load(&[b"h2"]).expect("the pair loads");
    let mut server = ServerConnection::new(server).expect("the server starts");
    let mut client = ClientConnection::new(client, ServerName::try_from("localhost").expect("a DNS name")).expect("the client starts");
    let mut wire = Vec::new();
    while client.is_handshaking() || server.is_handshaking() {
        wire.clear();
        client.write_tls(&mut wire).expect("the client writes its records");
        server.read_tls(&mut wire.as_slice()).expect("the server reads them");
        server.process_new_packets()?;
        wire.clear();
        server.write_tls(&mut wire).expect("the server writes its records");
        client.read_tls(&mut wire.as_slice()).expect("the client reads them");
        client.process_new_packets()?;
    }
    Ok(client.alpn_protocol().map(<[u8]>::to_vec))
}

/// A configuration trusting `cert`, offering `alpn`.
fn configured(cert: &Certified, alpn: &[&[u8]]) -> Arc<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the default versions")
        .with_root_certificates(cert.roots())
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    Arc::new(config)
}

fn hashed(tls: &ClientTls) -> u64 {
    let mut hasher = DefaultHasher::new();
    tls.hash(&mut hasher);
    hasher.finish()
}

mod ca_pem {
    use super::*;

    #[test]
    fn a_configuration_from_ca_pem_verifies_the_server_it_names_and_offers_the_alpn_given() {
        let config = ClientTls::ca_pem(localhost().cert_pem()).load(&[b"h2"]).expect("the PEM loads");
        assert_eq!(config.alpn_protocols, [b"h2".to_vec()]);
        assert_eq!(handshake(config), Ok(Some(b"h2".to_vec())), "the handshake settles `h2`");
    }

    #[test]
    fn a_configuration_from_another_ca_s_pem_refuses_the_server() {
        let stranger = Certified::self_signed(&["localhost"]);
        let config = ClientTls::ca_pem(stranger.cert_pem()).load(&[]).expect("the PEM loads");
        assert!(handshake(config).is_err(), "a server another CA signed was trusted");
    }

    #[test]
    fn pem_holding_no_certificate_is_refused() {
        let refused = ClientTls::ca_pem("not a certificate").load(&[]).expect_err("PEM with no certificate loaded");
        assert!(matches!(refused, TlsError::Certificate { path: None, cause: CertificateCause::NoneFound, .. }), "{refused:?}");
    }
}

mod from_config {
    use super::*;

    #[test]
    fn a_transport_needing_no_protocol_takes_the_configuration_as_given() {
        let given = configured(localhost(), &[b"x-custom"]);
        let loaded = ClientTls::from_config(Arc::clone(&given)).load(&[]).expect("it loads");
        assert!(Arc::ptr_eq(&given, &loaded), "the configuration was copied");
    }

    #[test]
    fn a_configuration_naming_no_protocol_is_given_the_transport_s_and_the_handed_one_is_kept() {
        let given = configured(localhost(), &[]);
        let loaded = ClientTls::from_config(Arc::clone(&given)).load(&[b"h2"]).expect("it loads");
        assert_eq!(loaded.alpn_protocols, [b"h2".to_vec()]);
        assert!(given.alpn_protocols.is_empty(), "the handed configuration was modified");
        assert_eq!(handshake(loaded), Ok(Some(b"h2".to_vec())), "the copy keeps the caller's roots");
    }

    #[test]
    fn a_configuration_naming_the_transport_s_protocol_among_others_offers_it_alone() {
        let given = configured(localhost(), &[b"http/1.1", b"h2"]);
        let loaded = ClientTls::from_config(given).load(&[b"h2"]).expect("it loads");
        assert_eq!(loaded.alpn_protocols, [b"h2".to_vec()]);
    }

    #[test]
    fn a_configuration_already_offering_the_transport_s_protocols_is_used_as_given() {
        let given = configured(localhost(), &[b"h2"]);
        let loaded = ClientTls::from_config(Arc::clone(&given)).load(&[b"h2"]).expect("it loads");
        assert!(Arc::ptr_eq(&given, &loaded), "an equal configuration was copied");
    }

    #[test]
    fn a_configuration_naming_a_protocol_and_missing_the_transport_s_is_refused() {
        let refused = ClientTls::from_config(configured(localhost(), &[b"http/1.1"])).load(&[b"h2"]).expect_err("a configuration without `h2` loaded");
        match &refused {
            TlsError::Alpn { required, given, missing, .. } => {
                assert_eq!((required.as_slice(), given.as_slice(), missing.as_slice()), (["h2".to_owned()].as_slice(), ["http/1.1".to_owned()].as_slice(), ["h2".to_owned()].as_slice()));
            }
            other => panic!("refused as {other:?}"),
        }
        assert!(refused.to_string().contains("which this transport needs"), "{refused}");
    }
}

mod equality {
    use super::*;

    #[test]
    fn values_naming_the_same_roots_are_equal_and_hash_alike() {
        let config = configured(localhost(), &[]);
        let same = [
            (ClientTls::system_roots(), ClientTls::system_roots()),
            (ClientTls::ca_pem("pem"), ClientTls::ca_pem(b"pem".to_vec())),
            (ClientTls::from_config(Arc::clone(&config)), ClientTls::from_config(Arc::clone(&config))),
        ];
        for (a, b) in same {
            assert_eq!(a, b);
            assert_eq!(hashed(&a), hashed(&b), "{a:?}");
        }
    }

    #[test]
    fn values_naming_other_roots_differ() {
        let differ = [
            (ClientTls::system_roots(), ClientTls::ca_pem("pem")),
            (ClientTls::ca_pem("pem"), ClientTls::ca_pem("other")),
            // Two configurations alike in every setting are two values: identity is the `Arc`.
            (ClientTls::from_config(configured(localhost(), &[])), ClientTls::from_config(configured(localhost(), &[]))),
        ];
        for (a, b) in differ {
            assert_ne!(a, b);
        }
    }

    #[test]
    fn debug_prints_the_constructor_and_not_the_pem() {
        assert_eq!(format!("{:?}", ClientTls::ca_pem("-----BEGIN secret")), "ClientTls::ca_pem(17 bytes)");
        assert_eq!(format!("{:?}", ClientTls::system_roots()), "ClientTls::system_roots()");
    }
}
