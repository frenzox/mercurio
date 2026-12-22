//! TLS support for the MQTT broker.

use std::sync::{Arc, RwLock};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer};
use rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

use crate::error::TlsError;

/// TLS configuration for the server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsConfig {
    /// Path to the certificate file (PEM format)
    pub cert_path: String,
    /// Path to the private key file (PEM format)
    pub key_path: String,
    /// Optional path to CA certificate for client authentication (mTLS)
    pub ca_path: Option<String>,
    /// With `ca_path`, refuse clients that present no certificate. When
    /// false, they connect and authenticate as on a listener without
    /// `ca_path`; a certificate that is presented must still be valid.
    pub require_certificate: bool,
    /// Certificate revocation lists (PEM) to check client certificates
    /// against; requires `ca_path`. Every certificate of a client's chain
    /// below the CA must be covered by a CRL from its issuer, or the client
    /// is refused, unless `crl_end_entity_only` or `crl_allow_unknown`
    /// relax it. By default, CRLs past their `nextUpdate` fail startup and
    /// reload (reload keeps the previous valid TLS configuration); set
    /// `crl_allow_expired` to permit expired CRLs.
    pub crl_path: Option<String>,
    /// Check only the client's own certificate against `crl_path`, and
    /// not the intermediate CAs that issued it
    pub crl_end_entity_only: bool,
    /// Accept certificates whose issuer has no CRL in `crl_path`, instead
    /// of refusing them as their revocation status is unknown
    pub crl_allow_unknown: bool,
    /// Permit CRLs in `crl_path` whose `nextUpdate` timestamp has passed.
    /// Off by default so a stale CRL fails closed on startup and reload.
    pub crl_allow_expired: bool,
    /// Oldest TLS version accepted
    pub min_version: TlsVersion,
    /// Take the client's user name from its certificate, in place of the
    /// user name and password it sends; requires `ca_path`
    pub username_from_certificate: Option<CertificateName>,
}

/// What part of a client certificate names the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CertificateName {
    /// The subject's Common Name, as mosquitto's `use_identity_as_username`
    CommonName,
    /// The whole subject in RFC 2253 form, such as `CN=alice,O=Example`, as
    /// mosquitto's `use_subject_as_username`
    Subject,
}

/// The oldest TLS version a listener accepts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsVersion {
    #[default]
    Tls12,
    Tls13,
}

setters!(TlsConfig {
    with_require_certificate => require_certificate: bool,
    with_crl_path => crl_path: Some(String),
    with_crl_end_entity_only => crl_end_entity_only: bool,
    with_crl_allow_unknown => crl_allow_unknown: bool,
    with_crl_allow_expired => crl_allow_expired: bool,
    with_min_version => min_version: TlsVersion,
    with_username_from_certificate => username_from_certificate: Some(CertificateName),
});

impl TlsConfig {
    /// Create a new TLS configuration.
    pub fn new(cert_path: impl Into<String>, key_path: impl Into<String>) -> Self {
        Self {
            cert_path: cert_path.into(),
            key_path: key_path.into(),
            ca_path: None,
            require_certificate: true,
            crl_path: None,
            crl_end_entity_only: false,
            crl_allow_unknown: false,
            crl_allow_expired: false,
            min_version: TlsVersion::default(),
            username_from_certificate: None,
        }
    }

    /// Enable client certificate authentication (mTLS).
    pub fn with_client_auth(mut self, ca_path: impl Into<String>) -> Self {
        self.ca_path = Some(ca_path.into());
        self
    }

    /// Reads the files and builds the rustls configuration they describe.
    pub fn server_config(&self) -> Result<Arc<ServerConfig>, TlsError> {
        let certificate_options = self.crl_path.is_some()
            || self.crl_end_entity_only
            || self.crl_allow_unknown
            || self.crl_allow_expired
            || self.username_from_certificate.is_some()
            || !self.require_certificate;
        if self.ca_path.is_none() && certificate_options {
            return Err(TlsError::NeedsCa);
        }
        if self.crl_path.is_none()
            && (self.crl_end_entity_only || self.crl_allow_unknown || self.crl_allow_expired)
        {
            return Err(TlsError::NeedsRevocationLists);
        }
        let certs = load_certs(&self.cert_path)?;
        let key = load_private_key(&self.key_path)?;

        let versions: &[&rustls::SupportedProtocolVersion] = match self.min_version {
            TlsVersion::Tls12 => rustls::DEFAULT_VERSIONS,
            TlsVersion::Tls13 => &[&rustls::version::TLS13],
        };
        // Named rather than taken from the process default, which rustls
        // can't pick when other crates enable a second provider
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(versions)
            .map_err(|e| TlsError::Versions(Box::new(e)))?;

        let config = if let Some(ref ca_path) = self.ca_path {
            // Enable client certificate authentication
            let ca_certs = load_certs(ca_path)?;
            let mut root_store = rustls::RootCertStore::empty();
            for cert in ca_certs {
                root_store
                    .add(cert)
                    .map_err(|e| TlsError::CaCertificate(Box::new(e)))?;
            }
            let mut verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(root_store),
                provider,
            );
            if let Some(crl_path) = &self.crl_path {
                verifier = verifier.with_crls(load_crls(crl_path, self.crl_allow_expired)?);
            }
            if self.crl_end_entity_only {
                verifier = verifier.only_check_end_entity_revocation();
            }
            if self.crl_allow_unknown {
                verifier = verifier.allow_unknown_revocation_status();
            }
            if !self.require_certificate {
                verifier = verifier.allow_unauthenticated();
            }
            let verifier = verifier
                .build()
                .map_err(|e| TlsError::ClientVerifier(Box::new(e)))?;
            config.with_client_cert_verifier(verifier)
        } else {
            // No client authentication
            config.with_no_client_auth()
        };

        let config = config
            .with_single_cert(certs, key)
            .map_err(|e| TlsError::Configure(Box::new(e)))?;

        Ok(Arc::new(config))
    }
}

/// The TLS a listener serves. Clones share their settings: a reload
/// through any of them reaches every listener given one. Connections
/// already up keep the settings they started with.
#[derive(Clone)]
pub struct Tls {
    current: Arc<RwLock<Arc<ServerConfig>>>,
    /// None for a configuration the embedder built
    files: Option<Arc<TlsConfig>>,
    username_from_certificate: Option<CertificateName>,
}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls")
            .field("files", &self.files)
            .field("username_from_certificate", &self.username_from_certificate)
            .finish_non_exhaustive()
    }
}

impl Tls {
    /// Reads the files of `config`, failing if they can't be used.
    pub fn new(config: TlsConfig) -> Result<Self, TlsError> {
        Ok(Self {
            current: Arc::new(RwLock::new(config.server_config()?)),
            username_from_certificate: config.username_from_certificate,
            files: Some(Arc::new(config)),
        })
    }

    /// Serves a rustls configuration built by the caller, for settings
    /// [`TlsConfig`] has no field for. With `username_from_certificate`,
    /// clients that present a certificate are named by it; whether they
    /// must present one, and what makes it valid, is up to `config`'s
    /// client verifier. [`Tls::reload`] has no files to read:
    /// [`Tls::set_server_config`] replaces the configuration instead.
    pub fn from_rustls(
        config: Arc<ServerConfig>,
        username_from_certificate: Option<CertificateName>,
    ) -> Self {
        Self {
            current: Arc::new(RwLock::new(config)),
            files: None,
            username_from_certificate,
        }
    }

    /// Reads the files again, for connections from now on. On error the
    /// settings in use are kept.
    pub fn reload(&self) -> Result<(), TlsError> {
        let Some(files) = &self.files else {
            return Err(TlsError::NotFromFiles);
        };
        self.set_server_config(files.server_config()?);
        Ok(())
    }

    /// Serves `config` to connections from now on.
    pub fn set_server_config(&self, config: Arc<ServerConfig>) {
        *self.current.write().unwrap() = config;
    }

    /// The files read, as given to [`Tls::new`]; None for a configuration
    /// from [`Tls::from_rustls`].
    pub fn files(&self) -> Option<&TlsConfig> {
        self.files.as_deref()
    }

    pub(crate) fn username_from_certificate(&self) -> Option<CertificateName> {
        self.username_from_certificate
    }

    pub(crate) fn acceptor(&self) -> TlsAcceptor {
        TlsAcceptor::from(Arc::clone(&self.current.read().unwrap()))
    }
}

/// Load certificates from a PEM file.
fn load_certs(path: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|source| TlsError::ReadCertificates {
            path: path.to_string(),
            source: Box::new(source),
        })?;

    if certs.is_empty() {
        return Err(TlsError::NoCertificates {
            path: path.to_string(),
        });
    }

    Ok(certs)
}

/// Load certificate revocation lists from a PEM file.
///
/// Parses each CRL and, unless `allow_expired` is true, refuses any CRL whose
/// `nextUpdate` timestamp is at or before the current system clock.
fn load_crls(
    path: &str,
    allow_expired: bool,
) -> Result<Vec<CertificateRevocationListDer<'static>>, TlsError> {
    let crls = CertificateRevocationListDer::pem_file_iter(path)
        .and_then(|crls| crls.collect::<Result<Vec<_>, _>>())
        .map_err(|source| TlsError::ReadRevocationLists {
            path: path.to_string(),
            source: Box::new(source),
        })?;

    if crls.is_empty() {
        return Err(TlsError::NoRevocationLists {
            path: path.to_string(),
        });
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0i64, |d| d.as_secs() as i64);
    for crl in &crls {
        let (_, parsed) = x509_parser::parse_x509_crl(crl.as_ref()).map_err(|e| {
            TlsError::InvalidRevocationList {
                path: path.to_string(),
                reason: e.to_string(),
            }
        })?;
        if !allow_expired {
            if let Some(next_update) = parsed.next_update() {
                if next_update.timestamp() <= now {
                    return Err(TlsError::ExpiredRevocationList {
                        path: path.to_string(),
                    });
                }
            }
        }
    }

    Ok(crls)
}

/// The name `part` of a DER certificate gives. Empty strings are ignored so an
/// empty CN or subject cannot produce an empty username.
pub(crate) fn certificate_name(cert: &CertificateDer<'_>, part: CertificateName) -> Option<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert).ok()?;
    match part {
        CertificateName::CommonName => {
            let cn = cert.subject().iter_common_name().next()?;
            cn.as_str()
                .ok()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }
        CertificateName::Subject => rfc2253(cert.subject()).filter(|s| !s.is_empty()),
    }
}

/// A distinguished name as RFC 2253 writes it: last component first,
/// attributes by their short names, special characters escaped.
fn rfc2253(name: &x509_parser::x509::X509Name<'_>) -> Option<String> {
    let registry = x509_parser::objects::oid_registry();
    let mut components = Vec::new();
    for rdn in name.iter() {
        let mut attributes = Vec::new();
        for attribute in rdn.iter() {
            let oid = attribute.attr_type();
            let key = x509_parser::objects::oid2abbrev(oid, registry)
                .map(str::to_string)
                .unwrap_or_else(|_| oid.to_id_string());
            attributes.push(format!("{key}={}", escape(attribute.as_str().ok()?)));
        }
        components.push(attributes.join("+"));
    }
    components.reverse();
    Some(components.join(","))
}

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    let last = value.chars().count().saturating_sub(1);
    for (i, c) in value.chars().enumerate() {
        let leading = i == 0 && (c == ' ' || c == '#');
        let trailing = i == last && c == ' ';
        if leading || trailing || matches!(c, ',' | '+' | '"' | '\\' | '<' | '>' | ';') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Load the first private key, in PKCS#1, PKCS#8 or SEC1 format, from a PEM
/// file.
fn load_private_key(path: &str) -> Result<PrivateKeyDer<'static>, TlsError> {
    PrivateKeyDer::from_pem_file(path).map_err(|source| TlsError::ReadKey {
        path: path.to_string(),
        source: Box::new(source),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tls_config_new() {
        let config = TlsConfig::new("/path/to/cert.pem", "/path/to/key.pem");
        assert_eq!(config.cert_path, "/path/to/cert.pem");
        assert_eq!(config.key_path, "/path/to/key.pem");
        assert!(config.ca_path.is_none());
    }

    #[test]
    fn test_rfc2253_escaping() {
        assert_eq!(escape("Acme, Inc"), "Acme\\, Inc");
        assert_eq!(escape(" #x+y "), "\\ #x\\+y\\ ");
        assert_eq!(escape("#tag"), "\\#tag");
        assert_eq!(escape("plain"), "plain");
    }

    #[test]
    fn test_client_certificate_options_need_a_ca() {
        let mut config = TlsConfig::new("/path/to/cert.pem", "/path/to/key.pem");
        config.username_from_certificate = Some(CertificateName::CommonName);
        let Err(error) = Tls::new(config) else {
            panic!("accepted identity_as_username without a CA");
        };
        assert!(matches!(error, TlsError::NeedsCa), "{error}");
        assert!(error.to_string().contains("need a CA"), "{error}");
    }

    #[test]
    fn test_tls_config_with_client_auth() {
        let config = TlsConfig::new("/path/to/cert.pem", "/path/to/key.pem")
            .with_client_auth("/path/to/ca.pem");
        assert!(config.ca_path.is_some());
        assert_eq!(config.ca_path.unwrap(), "/path/to/ca.pem");
    }
}
