use std::error::Error;
use std::fmt;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_native_certs::CertificateResult;
use rustls_pki_types::pem::{self, PemObject};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

/// A server's TLS certificate chain and private key, loaded with rustls, or a rustls
/// configuration the caller built.
///
/// Nothing is read or parsed where a `Tls` is built: the server calls [`load`](Self::load) in its
/// `prepare`, so an unreadable file, a bad certificate or a key that does not match it fails
/// startup as `StartupError::Configure` beside every other configuration error, never inside the
/// serve loop. ALPN is set per transport at load: `h2` and `http/1.1` for HTTP, `h2` for gRPC.
///
/// The PEM constructors build a configuration with the crypto provider the process installed as
/// rustls's default (`CryptoProvider::install_default`), read at [`load`](Self::load), or with
/// rustls's `ring` provider when none is installed; loading installs none. They enable TLS 1.2 and
/// 1.3 and no client authentication; [`from_config`](Self::from_config) covers anything else.
///
/// ```
/// use ulo_net::Tls;
///
/// // Nothing is read here.
/// let tls = Tls::from_pem_files("certs/server.pem", "certs/server.key");
/// # let _ = tls;
///
/// // A transport loads it in its `prepare`.
/// # let cert = ulo_test_certs::localhost();
/// let tls = Tls::from_pem(cert.cert_pem(), cert.key_pem());
/// let config = tls.load(&[b"h2", b"http/1.1"])?;
/// assert_eq!(config.alpn_protocols, [b"h2".to_vec(), b"http/1.1".to_vec()]);
/// # Ok::<(), ulo_net::TlsError>(())
/// ```
#[derive(Clone)]
pub struct Tls {
    source: Source,
}

#[derive(Clone)]
enum Source {
    PemFiles { cert: PathBuf, key: PathBuf },
    Pem { cert: Vec<u8>, key: Vec<u8> },
    Config(Arc<ServerConfig>),
}

impl Tls {
    /// PEM files: the certificate chain, leaf first, and its private key (PKCS#8, PKCS#1 or SEC1,
    /// not encrypted). The crypto provider decides which keys load: `ring` takes RSA, ECDSA on
    /// P-256 and P-384, and Ed25519.
    ///
    /// The files are read at [`load`](Self::load), in the server's `prepare`, not here.
    pub fn from_pem_files(cert: impl Into<PathBuf>, key: impl Into<PathBuf>) -> Tls {
        Tls { source: Source::PemFiles { cert: cert.into(), key: key.into() } }
    }

    /// PEM bytes already in memory, laid out as [`from_pem_files`](Self::from_pem_files) reads them.
    pub fn from_pem(cert: impl Into<Vec<u8>>, key: impl Into<Vec<u8>>) -> Tls {
        Tls { source: Source::Pem { cert: cert.into(), key: key.into() } }
    }

    /// A rustls configuration built by the caller, for what the PEM constructors cannot say:
    /// verifying client certificates (`with_client_cert_verifier`), a certificate resolver that
    /// picks by SNI, session tickets, a crypto provider other than the one the PEM constructors
    /// pick.
    ///
    /// The server still sets the ALPN protocols its transport needs, so HTTP/2 is not switched off
    /// by accident. At [`load`](Self::load) the given `alpn_protocols` are read against the
    /// protocols the transport needs (`h2` and `http/1.1` for HTTP):
    ///
    /// - empty, or naming `acme-tls/1` alone: the configuration expresses no choice among
    ///   application protocols, so the server sets the protocols it needs, followed by
    ///   `acme-tls/1` when the configuration names it;
    /// - naming every protocol the transport needs: accepted, and the server offers exactly the
    ///   transport's protocols in its order, followed by `acme-tls/1` when the configuration
    ///   names it (RFC 8737: the certificate resolver answers it inside the handshake and no
    ///   application protocol is spoken on it). Any other further protocol (`h3`) is dropped from
    ///   that list, since a client that negotiated it would reach a server that cannot speak it; a
    ///   client offering only such a protocol gets a TLS alert at the handshake;
    /// - naming an application protocol and missing one the transport needs, `h2` only or
    ///   `http/1.1` only for HTTP, `http/1.1` only for gRPC, `h3` alone: refused as
    ///   [`TlsError::Alpn`], which `listen` reports as `StartupError::Configure`.
    ///
    /// A transport that needs no protocol (the TCP link) takes the configuration as given. The
    /// handed `Arc` is never modified: a configuration whose protocols change is copied, with
    /// everything else it set, and one whose list already equals the one the server offers is used
    /// as given.
    pub fn from_config(config: Arc<ServerConfig>) -> Tls {
        Tls { source: Source::Config(config) }
    }

    /// Reads and parses the certificate and key, checks that they match, and builds the server
    /// configuration with `alpn` as the protocols offered, in preference order. For a [`Tls`]
    /// made by [`from_config`](Self::from_config) it reconciles the given configuration's ALPN
    /// with `alpn` by that constructor's rule instead. The server's runtime crate builds its
    /// acceptor from the result.
    ///
    /// Each call reads the files again. An application does not call it; a server does.
    ///
    /// # Errors
    ///
    /// - [`TlsError::Read`]: a file cannot be read.
    /// - [`TlsError::Certificate`]: no `CERTIFICATE` section, or one that is not valid PEM.
    /// - [`TlsError::PrivateKey`]: no key, which is also the answer for an encrypted one, a key
    ///   that is not valid PEM or that the crypto provider does not support, or a key that is not
    ///   the certificate's.
    /// - [`TlsError::Alpn`]: a [`from_config`](Self::from_config) configuration that names an
    ///   application protocol and lacks one in `alpn`.
    /// - [`TlsError::Rustls`]: rustls refused the configuration for another reason, a leaf that is
    ///   valid PEM and no X.509 certificate among them. The certificates after the leaf are not
    ///   checked.
    pub fn load(&self, alpn: &[&[u8]]) -> Result<Arc<ServerConfig>, TlsError> {
        if let Source::Config(given) = &self.source {
            return reconcile_alpn(given, alpn);
        }
        let (certs, key) = match &self.source {
            Source::PemFiles { cert, key } => (
                certificates(&read(cert)?).map_err(|cause| TlsError::Certificate { path: Some(cert.clone()), cause })?,
                private_key(&read(key)?).map_err(|cause| TlsError::PrivateKey { path: Some(key.clone()), cause })?,
            ),
            Source::Pem { cert, key } => (
                certificates(cert).map_err(|cause| TlsError::Certificate { path: None, cause })?,
                private_key(key).map_err(|cause| TlsError::PrivateKey { path: None, cause })?,
            ),
            Source::Config(_) => unreachable!("a given configuration returned above"),
        };
        let provider = CryptoProvider::get_default().map_or_else(ring, Arc::clone);
        // rustls would refuse these bytes inside `with_single_cert` with a free-text error; asking
        // the provider first keeps the cause a variant of ours.
        if provider.key_provider.load_private_key(key.clone_key()).is_err() {
            return Err(TlsError::PrivateKey { path: key_path(&self.source), cause: KeyCause::Unrecognised });
        }
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(TlsError::Rustls)?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|error| match error {
                rustls::Error::InconsistentKeys(_) => {
                    TlsError::PrivateKey { path: key_path(&self.source), cause: KeyCause::DoesNotMatchCertificate }
                }
                error => TlsError::Rustls(error),
            })?;
        config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
        Ok(Arc::new(config))
    }
}

/// The certificate roots a client trusts to verify its server, loaded with rustls, or a rustls
/// client configuration the caller built: the client's counterpart of [`Tls`].
///
/// Nothing is read or parsed where a `ClientTls` is built: the link loads it where a client takes
/// it, so an unreadable trust store or a bad CA certificate is refused there rather than at the
/// first call. ALPN is set per transport at load: `h2` for gRPC, none for the TCP link.
///
/// [`system_roots`](Self::system_roots) and [`ca_pem`](Self::ca_pem) build a configuration with
/// the crypto provider the process installed as rustls's default, read at [`load`](Self::load),
/// or with rustls's `ring` provider when none is installed, as [`Tls`] does. They enable TLS 1.2
/// and 1.3 and present no client certificate; [`from_config`](Self::from_config) covers anything
/// else.
///
/// ```
/// use ulo_net::ClientTls;
///
/// // Nothing is read here.
/// let tls = ClientTls::system_roots();
/// # let _ = tls;
///
/// // A link loads it where a client takes it.
/// # let cert = ulo_test_certs::localhost();
/// let tls = ClientTls::ca_pem(cert.cert_pem());
/// let config = tls.load(&[b"h2"])?;
/// assert_eq!(config.alpn_protocols, [b"h2".to_vec()]);
/// # Ok::<(), ulo_net::TlsError>(())
/// ```
///
/// Two values are equal when they name the same roots: both `system_roots`, the same PEM bytes,
/// or the same `Arc` handed to `from_config`.
#[derive(Clone)]
pub struct ClientTls {
    source: ClientSource,
}

#[derive(Clone)]
enum ClientSource {
    SystemRoots,
    CaPem(Vec<u8>),
    Config(Arc<ClientConfig>),
}

impl ClientTls {
    /// The platform's trust store, read at [`load`](Self::load): a store holding no certificate
    /// rustls can use is refused as [`TlsError::PlatformRoots`].
    pub fn system_roots() -> ClientTls {
        ClientTls { source: ClientSource::SystemRoots }
    }

    /// The CA certificates in `pem`, for a server whose certificate a private CA signed. Parsed at
    /// [`load`](Self::load).
    pub fn ca_pem(pem: impl Into<Vec<u8>>) -> ClientTls {
        ClientTls { source: ClientSource::CaPem(pem.into()) }
    }

    /// A rustls configuration built by the caller, for what the other constructors cannot say: a
    /// client certificate (`with_client_auth_cert`), a custom certificate verifier, a crypto
    /// provider other than the one they pick.
    ///
    /// At [`load`](Self::load) the given `alpn_protocols` are read against the protocols the
    /// transport needs, `h2` for gRPC: empty, the transport's are offered; naming each of them,
    /// the client offers exactly the transport's, in its order; naming a protocol and missing one
    /// the transport needs, refused as [`TlsError::Alpn`]. A transport that needs no protocol (the
    /// TCP link) takes the configuration as given. The handed `Arc` is never modified: a
    /// configuration whose protocols change is copied.
    pub fn from_config(config: Arc<ClientConfig>) -> ClientTls {
        ClientTls { source: ClientSource::Config(config) }
    }

    /// Builds the client configuration with `alpn` as the protocols offered, in preference order,
    /// reading the platform's trust store or parsing the PEM; for a [`ClientTls`] made by
    /// [`from_config`](Self::from_config) it reconciles the given configuration's ALPN with `alpn`
    /// by that constructor's rule instead. The link's runtime crate builds its connector from the
    /// result.
    ///
    /// Each call reads the store or parses the PEM again. An application does not call it; a link
    /// does.
    ///
    /// # Errors
    ///
    /// - [`TlsError::PlatformRoots`]: the platform's trust store yields no certificate rustls can
    ///   use.
    /// - [`TlsError::Certificate`]: no `CERTIFICATE` section in the PEM, or one that does not
    ///   parse or that rustls refuses as a root.
    /// - [`TlsError::Alpn`]: a [`from_config`](Self::from_config) configuration that names an
    ///   application protocol and lacks one in `alpn`.
    /// - [`TlsError::Rustls`]: rustls refused the configuration for another reason.
    pub fn load(&self, alpn: &[&[u8]]) -> Result<Arc<ClientConfig>, TlsError> {
        self.load_with(alpn, rustls_native_certs::load_native_certs)
    }

    /// [`load`](Self::load) with the platform's trust store read through `platform`.
    fn load_with(&self, alpn: &[&[u8]], platform: fn() -> CertificateResult) -> Result<Arc<ClientConfig>, TlsError> {
        let mut roots = RootCertStore::empty();
        match &self.source {
            ClientSource::Config(given) => return reconcile_client_alpn(given, alpn),
            ClientSource::SystemRoots => {
                let found = platform();
                let (added, _) = roots.add_parsable_certificates(found.certs);
                if added == 0 {
                    return Err(TlsError::PlatformRoots { errors: found.errors.iter().map(ToString::to_string).collect() });
                }
            }
            ClientSource::CaPem(pem) => {
                let certs = certificates(pem).map_err(|cause| TlsError::Certificate { path: None, cause })?;
                for (index, cert) in certs.into_iter().enumerate() {
                    roots.add(cert).map_err(|error| TlsError::Certificate {
                        path: None,
                        cause: CertificateCause::Unparseable { index, reason: error.to_string() },
                    })?;
                }
            }
        }
        let provider = CryptoProvider::get_default().map_or_else(ring, Arc::clone);
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(TlsError::Rustls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
        Ok(Arc::new(config))
    }
}

impl PartialEq for ClientTls {
    fn eq(&self, other: &Self) -> bool {
        match (&self.source, &other.source) {
            (ClientSource::SystemRoots, ClientSource::SystemRoots) => true,
            (ClientSource::CaPem(a), ClientSource::CaPem(b)) => a == b,
            (ClientSource::Config(a), ClientSource::Config(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for ClientTls {}

impl Hash for ClientTls {
    fn hash<H: Hasher>(&self, state: &mut H) {
        mem::discriminant(&self.source).hash(state);
        match &self.source {
            ClientSource::SystemRoots => {}
            ClientSource::CaPem(pem) => pem.hash(state),
            ClientSource::Config(config) => Arc::as_ptr(config).hash(state),
        }
    }
}

/// Prints the constructor, not the PEM bytes or the configuration.
impl fmt::Debug for ClientTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.source {
            ClientSource::SystemRoots => f.write_str("ClientTls::system_roots()"),
            ClientSource::CaPem(pem) => write!(f, "ClientTls::ca_pem({} bytes)", pem.len()),
            ClientSource::Config(_) => f.write_str("ClientTls::from_config(..)"),
        }
    }
}

/// [`ClientTls::from_config`]'s ALPN rule.
fn reconcile_client_alpn(given: &Arc<ClientConfig>, required: &[&[u8]]) -> Result<Arc<ClientConfig>, TlsError> {
    if required.is_empty() {
        return Ok(Arc::clone(given));
    }
    let named = &given.alpn_protocols;
    let missing: Vec<String> =
        required.iter().filter(|protocol| !named.iter().any(|n| n == **protocol)).map(|protocol| String::from_utf8_lossy(protocol).into_owned()).collect();
    if !named.is_empty() && !missing.is_empty() {
        return Err(TlsError::Alpn {
            required: required.iter().map(|protocol| String::from_utf8_lossy(protocol).into_owned()).collect(),
            given: named.iter().map(|protocol| String::from_utf8_lossy(protocol).into_owned()).collect(),
            missing,
        });
    }
    let protocols: Vec<Vec<u8>> = required.iter().map(|protocol| protocol.to_vec()).collect();
    if &protocols == named {
        return Ok(Arc::clone(given));
    }
    let mut config = ClientConfig::clone(given);
    config.alpn_protocols = protocols;
    Ok(Arc::new(config))
}

/// rustls's `ring` provider, the backend this crate enables, for a process that installed no
/// default. Named here rather than taken from `ServerConfig::builder`, which installs a process
/// default as a side effect and panics when the build enables both rustls backends.
// rustls 0.23.48 deprecates `ring::default_provider` for lacking post-quantum key exchange and
// offers no other way to build the `ring` provider. `allow` rather than `expect`, since older 0.23
// releases carry no deprecation.
#[allow(deprecated)]
fn ring() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn key_path(source: &Source) -> Option<PathBuf> {
    match source {
        Source::PemFiles { key, .. } => Some(key.clone()),
        Source::Pem { .. } | Source::Config(_) => None,
    }
}

/// RFC 8737's validation protocol: the certificate resolver answers it inside the handshake and
/// the validator closes the connection after, so the transport never has to speak it.
const ACME_TLS_1: &[u8] = b"acme-tls/1";

fn reconcile_alpn(given: &Arc<ServerConfig>, required: &[&[u8]]) -> Result<Arc<ServerConfig>, TlsError> {
    if required.is_empty() {
        return Ok(Arc::clone(given));
    }
    let named = &given.alpn_protocols;
    let missing: Vec<String> =
        required.iter().filter(|protocol| !named.iter().any(|n| n == **protocol)).map(|protocol| String::from_utf8_lossy(protocol).into_owned()).collect();
    // A configuration naming no application protocol (empty, or `acme-tls/1` alone) says nothing
    // about them, so the transport's are supplied; one naming any has made a choice the transport
    // cannot honour unless it covers all of the transport's.
    let chose = named.iter().any(|n| n.as_slice() != ACME_TLS_1);
    if chose && !missing.is_empty() {
        return Err(TlsError::Alpn {
            required: required.iter().map(|protocol| String::from_utf8_lossy(protocol).into_owned()).collect(),
            given: named.iter().map(|protocol| String::from_utf8_lossy(protocol).into_owned()).collect(),
            missing,
        });
    }
    let mut protocols: Vec<Vec<u8>> = required.iter().map(|protocol| protocol.to_vec()).collect();
    if named.iter().any(|n| n.as_slice() == ACME_TLS_1) {
        protocols.push(ACME_TLS_1.to_vec());
    }
    if &protocols == named {
        return Ok(Arc::clone(given));
    }
    let mut config = ServerConfig::clone(given);
    config.alpn_protocols = protocols;
    Ok(Arc::new(config))
}

fn read(path: &Path) -> Result<Vec<u8>, TlsError> {
    fs::read(path).map_err(|source| TlsError::Read { path: path.to_owned(), source })
}

fn certificates(bytes: &[u8]) -> Result<Vec<CertificateDer<'static>>, CertificateCause> {
    let mut certs = Vec::new();
    for (index, cert) in CertificateDer::pem_slice_iter(bytes).enumerate() {
        match cert {
            Ok(cert) => certs.push(cert),
            Err(error) => return Err(CertificateCause::Unparseable { index, reason: error.to_string() }),
        }
    }
    if certs.is_empty() {
        return Err(CertificateCause::NoneFound);
    }
    Ok(certs)
}

fn private_key(bytes: &[u8]) -> Result<PrivateKeyDer<'static>, KeyCause> {
    PrivateKeyDer::from_pem_slice(bytes).map_err(|error| match error {
        pem::Error::NoItemsFound => KeyCause::NoneFound,
        error => KeyCause::Unparseable { reason: error.to_string() },
    })
}

/// Why a certificate PEM was refused.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CertificateCause {
    /// The PEM holds no `CERTIFICATE` section.
    NoneFound,
    /// The `index`th section, counting from 0, is not valid PEM, or is no certificate rustls takes
    /// as a [`ClientTls`] root.
    #[non_exhaustive]
    Unparseable {
        /// The section's position, from 0.
        index: usize,
        /// The PEM parser's message, or rustls's for a refused root.
        reason: String,
    },
}

impl fmt::Display for CertificateCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CertificateCause::NoneFound => f.write_str("no `CERTIFICATE` section found"),
            CertificateCause::Unparseable { index, reason } => write!(f, "section {index} does not parse: {reason}"),
        }
    }
}

/// Why a private key PEM was refused.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyCause {
    /// The PEM holds no private key section. An `ENCRYPTED PRIVATE KEY` section is not counted as
    /// one.
    NoneFound,
    /// The key section did not parse.
    #[non_exhaustive]
    Unparseable {
        /// The PEM parser's message.
        reason: String,
    },
    /// The section parses as PEM and holds bytes that are no private key the crypto provider
    /// supports: with `ring`, anything but RSA, ECDSA on P-256 or P-384, and Ed25519.
    Unrecognised,
    /// The key parses and is not the certificate's.
    DoesNotMatchCertificate,
}

impl fmt::Display for KeyCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyCause::NoneFound => f.write_str("no private key section found"),
            KeyCause::Unparseable { reason } => write!(f, "does not parse: {reason}"),
            KeyCause::Unrecognised => f.write_str("is not an RSA, ECDSA or EdDSA private key"),
            KeyCause::DoesNotMatchCertificate => f.write_str("does not match the certificate"),
        }
    }
}

/// Why a server's or a client's TLS configuration could not be loaded.
#[non_exhaustive]
#[derive(Debug)]
pub enum TlsError {
    /// A certificate or key file could not be read; `source.kind()` says why.
    #[non_exhaustive]
    Read {
        /// The file.
        path: PathBuf,
        /// The read's error.
        source: io::Error,
    },
    /// The certificate PEM holds no certificate, or one that does not parse.
    #[non_exhaustive]
    Certificate {
        /// The file it was read from, `None` for PEM given in memory.
        path: Option<PathBuf>,
        /// What is wrong with it.
        cause: CertificateCause,
    },
    /// The key PEM holds no private key, one that does not parse or is not a supported key, or one
    /// that is not the certificate's.
    #[non_exhaustive]
    PrivateKey {
        /// The file it was read from, `None` for PEM given in memory.
        path: Option<PathBuf>,
        /// What is wrong with it.
        cause: KeyCause,
    },
    /// A configuration given to [`Tls::from_config`] or [`ClientTls::from_config`] names an
    /// application protocol and omits one the transport needs. Each protocol is its bytes as text,
    /// lossily.
    #[non_exhaustive]
    Alpn {
        /// What the transport needs.
        required: Vec<String>,
        /// What the configuration names.
        given: Vec<String>,
        /// The part of `required` it lacks.
        missing: Vec<String>,
    },
    /// The platform's trust store, which [`ClientTls::system_roots`] reads, yields no certificate
    /// rustls can use.
    #[non_exhaustive]
    PlatformRoots {
        /// What reading the store reported, each error as text.
        errors: Vec<String>,
    },
    /// rustls refused the configuration for another reason.
    Rustls(rustls::Error),
}

const _: () = assert!(size_of::<TlsError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::Read { path, source } => write!(f, "cannot read `{}`: {source}", path.display()),
            TlsError::Certificate { path: Some(path), cause } => write!(f, "bad TLS certificate: `{}`: {cause}", path.display()),
            TlsError::Certificate { path: None, cause } => write!(f, "bad TLS certificate: {cause}"),
            TlsError::PrivateKey { path: Some(path), cause } => write!(f, "bad TLS private key: `{}`: {cause}", path.display()),
            TlsError::PrivateKey { path: None, cause } => write!(f, "bad TLS private key: {cause}"),
            TlsError::Alpn { required, given, missing } => write!(
                f,
                "bad TLS configuration: its ALPN protocols {given:?} lack {missing:?}, which this transport needs (it offers {required:?}); leave `alpn_protocols` empty or name them all"
            ),
            TlsError::PlatformRoots { errors } if errors.is_empty() => f.write_str("the platform's trust store holds no certificate"),
            TlsError::PlatformRoots { errors } => {
                write!(f, "the platform's trust store yields no usable certificate: {}", errors.join("; "))
            }
            TlsError::Rustls(error) => write!(f, "TLS configuration refused: {error}"),
        }
    }
}

impl Error for TlsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            TlsError::Read { source, .. } => Some(source),
            TlsError::Rustls(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use rustls_native_certs::CertificateResult;
    use ulo_test_certs::localhost;

    use super::{ClientTls, TlsError};

    #[test]
    fn a_platform_store_with_no_certificate_refuses_system_roots() {
        let refused = ClientTls::system_roots().load_with(&[], CertificateResult::default).expect_err("an empty store loaded");
        assert!(matches!(&refused, TlsError::PlatformRoots { errors } if errors.is_empty()), "{refused:?}");
    }

    #[test]
    fn system_roots_trust_what_the_platform_store_holds() {
        let platform = || {
            let mut found = CertificateResult::default();
            found.certs.push(localhost().cert_der().clone());
            found
        };
        let config = ClientTls::system_roots().load_with(&[b"h2"], platform).expect("a store with a certificate loads");
        assert_eq!(config.alpn_protocols, [b"h2".to_vec()]);
    }
}
