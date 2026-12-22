//! Server error types.

use std::fmt;

use mercurio_core::reason::ReasonCode;

/// Server-specific errors.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServerError {
    /// TLS configuration error.
    #[error("TLS error: {0}")]
    Tls(#[from] TlsError),

    /// I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Configuration error.
    #[error("Configuration error: {0}")]
    Config(#[from] ConfigError),

    /// The broker's state couldn't be read from storage.
    #[error("Storage error: {0}")]
    Storage(#[from] mercurio_storage::StorageError),
}

/// TLS settings that can't be served, or files they name that can't be
/// read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TlsError {
    #[error(
        "Revocation lists, optional client certificates and certificate identities need a CA \
         to verify clients with"
    )]
    NeedsCa,
    #[error("How revocation lists are checked needs revocation lists to check")]
    NeedsRevocationLists,
    #[error("Failed to read certs from '{path}': {source}")]
    ReadCertificates {
        path: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("No certificates found in '{path}'")]
    NoCertificates { path: String },
    #[error("Failed to read CRLs from '{path}': {source}")]
    ReadRevocationLists {
        path: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("No certificate revocation lists found in '{path}'")]
    NoRevocationLists { path: String },
    #[error("Invalid certificate revocation list in '{path}': {reason}")]
    InvalidRevocationList { path: String, reason: String },
    #[error(
        "Certificate revocation list in '{path}' is expired (past nextUpdate); refresh the CRL \
         or set crl_allow_expired = true to permit stale CRLs"
    )]
    ExpiredRevocationList { path: String },
    #[error("Failed to read key from '{path}': {source}")]
    ReadKey {
        path: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("Unsupported TLS versions: {0}")]
    Versions(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("Failed to add CA cert: {0}")]
    CaCertificate(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("Failed to build client verifier: {0}")]
    ClientVerifier(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("Failed to configure TLS: {0}")]
    Configure(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// [`Tls::reload`](crate::tls::Tls::reload) of a configuration built
    /// with [`Tls::from_rustls`](crate::tls::Tls::from_rustls)
    #[error("the TLS configuration was not read from files")]
    NotFromFiles,
}

/// A listener or broker setting that can't be served.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConfigError {
    /// Its position among the broker's listeners, from 0, in the order
    /// they were given
    pub listener: usize,
    /// Its address or socket path; empty for a socket without one
    pub name: String,
    pub kind: ConfigErrorKind,
    broker: bool,
}

impl ConfigError {
    pub(crate) fn listener(listener: usize, name: String, kind: ConfigErrorKind) -> Self {
        Self {
            listener,
            name,
            kind,
            broker: false,
        }
    }

    pub(crate) fn broker(kind: ConfigErrorKind) -> Self {
        Self {
            listener: 0,
            name: String::new(),
            kind,
            broker: true,
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.broker {
            return write!(f, "broker configuration: {}", self.kind);
        }
        match self.name.is_empty() {
            true => write!(f, "listener {}: {}", self.listener, self.kind),
            false => write!(
                f,
                "listener {} ({}): {}",
                self.listener, self.name, self.kind
            ),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.kind)
    }
}

/// What is wrong with a listener's settings.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigErrorKind {
    #[error(
        "only a Unix socket listener can be trusted: anyone who reaches a TCP one would \
         administer the broker"
    )]
    TrustedTcp,
    #[error(
        "a trusted listener skips authentication and access control, so it takes no auth or \
         plugins"
    )]
    TrustedWithAuth,
    #[error(
        "a trusted listener can't sit behind a proxy: the kernel reports the proxy's \
         credentials, so every remote client would be trusted"
    )]
    TrustedBehindProxy,
    #[error("a trusted listener verifies no user names, so it can't use them as client ids")]
    TrustedUsernameAsClientId,
    #[error(
        "mount point `{0}` has a wildcard: its clients' topic filters would reach other mount \
         points' topics"
    )]
    MountPointWildcard(String),
    #[error(
        "mount point `{0}` is invalid: mount points cannot start with `$` or contain null bytes"
    )]
    InvalidMountPoint(String),
    #[error("{0} must be greater than zero")]
    ZeroLimit(&'static str),
    /// Names the setting: `http_dir`, `allowed_origins`, `health` or
    /// `metrics`
    #[error("{0} only applies to WebSocket listeners")]
    WebSocketOnly(&'static str),
    #[error(
        "a PROXY header can claim any address, so proxy_protocol needs proxy_from to name the \
         proxies that may send it; to let any peer send one, set proxy_from to \
         [\"0.0.0.0/0\", \"::/0\"]"
    )]
    ProxyFromRequired,
    #[error(
        "a Unix socket's clients have no address for proxy_from to match; its file permissions \
         decide who may connect"
    )]
    ProxyFromOnUnix,
    #[error("a peer filter needs a Unix socket listener")]
    PeerFilterOnTcp,
}

/// Why the broker stopped handling a client, or one of its packets: the
/// client broke the protocol, its connection failed, or storage did.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// The client broke the protocol, or is refused; the reason code is the
    /// one to tell it
    #[error("MQTT Error: {0}")]
    Reason(ReasonCode),
    #[error("I/O Error: {0}")]
    Io(#[from] std::io::Error),
    /// A packet that couldn't be decoded or encoded, other than for a
    /// reason code or I/O
    #[error(transparent)]
    Codec(mercurio_core::error::Error),
    #[error("Storage error: {0}")]
    Storage(#[from] mercurio_storage::StorageError),
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

impl From<ReasonCode> for Error {
    fn from(reason: ReasonCode) -> Self {
        Error::Reason(reason)
    }
}

impl From<mercurio_core::error::Error> for Error {
    fn from(error: mercurio_core::error::Error) -> Self {
        match error {
            mercurio_core::error::Error::Reason(reason) => Error::Reason(reason),
            mercurio_core::error::Error::Io(e) => Error::Io(e),
            other => Error::Codec(other),
        }
    }
}
