#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use std::fmt;
use std::str::FromStr;

use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

/// The mechanism's name, the MQTT Authentication Method.
pub const MECHANISM: &str = "SCRAM-SHA-256";

/// The fewest PBKDF2 iterations RFC 7677 allows. A client refuses a server
/// that asks for fewer, as their only use would be to make its proof
/// cheaper to guess passwords from.
pub const MIN_ITERATIONS: u32 = 4096;

/// The most PBKDF2 iterations [`ScramClient`] accepts from a server, so a
/// malicious peer cannot lock up the client's CPU with `i=u32::MAX`.
pub const MAX_ITERATIONS: u32 = 5_000_000;

/// PBKDF2 iterations for new credentials.
///
/// With SCRAM the client derives the salted password on every exchange,
/// and the server only once, when the password is set, so the count costs
/// the server nothing per login. It is OWASP's current figure for
/// PBKDF2-HMAC-SHA256: about a quarter of a second on a desktop CPU for each
/// guess an attacker makes from stolen keys. [`ScramClient`] keeps the salted
/// password between exchanges, so a client pays it once, not on every
/// reconnection.
pub const DEFAULT_ITERATIONS: u32 = 600_000;

/// Length of a SHA-256 key, proof or signature.
pub const KEY_LEN: usize = 32;

/// A SHA-256 sized key.
pub type Key = [u8; KEY_LEN];

/// Bytes of salt [`StoredCredentials::generate`] picks.
const SALT_LEN: usize = 16;

/// Random bytes in a nonce, before base64.
const NONCE_LEN: usize = 18;

/// The GS2 header of a client that does not use channel binding.
const GS2_HEADER: &str = "n,,";
const GS2_HEADER_SUPPORTED_UNUSED: &str = "y,,";
const GS2_HEADER_TLS_EXPORTER: &str = "p=tls-exporter,,";

pub const MECHANISM_PLUS: &str = "SCRAM-SHA-256-PLUS";
pub const TLS_EXPORTER_LABEL: &[u8] = b"EXPORTER-Channel-Binding";
/// Bytes of tls-exporter channel binding data
pub const TLS_EXPORTER_LEN: usize = 32;

/// What the client puts in the GS2 header.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientBinding {
    /// `n`: the client does not support channel binding
    Unsupported,
    /// `y`: the client supports channel binding and believes the server does
    /// not, so a server that does can detect a downgrade (RFC 5802 §6)
    SupportedButUnused,
    /// `p=tls-exporter`, bound to this data
    TlsExporter([u8; TLS_EXPORTER_LEN]),
}

impl fmt::Debug for ClientBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientBinding::Unsupported => f.write_str("Unsupported"),
            ClientBinding::SupportedButUnused => f.write_str("SupportedButUnused"),
            ClientBinding::TlsExporter(_) => f.write_str("TlsExporter(<redacted>)"),
        }
    }
}

impl Drop for ClientBinding {
    fn drop(&mut self) {
        if let ClientBinding::TlsExporter(data) = self {
            data.zeroize();
        }
    }
}

impl ClientBinding {
    /// The `c=` value: the GS2 header followed by the binding data.
    fn channel_binding(&self) -> String {
        match self {
            ClientBinding::Unsupported => STANDARD.encode(GS2_HEADER),
            ClientBinding::SupportedButUnused => STANDARD.encode(GS2_HEADER_SUPPORTED_UNUSED),
            ClientBinding::TlsExporter(data) => {
                let mut bytes = GS2_HEADER_TLS_EXPORTER.as_bytes().to_vec();
                bytes.extend_from_slice(data);
                let encoded = STANDARD.encode(&bytes);
                bytes.zeroize();
                encoded
            }
        }
    }

    fn gs2_header(&self) -> &'static str {
        match self {
            ClientBinding::Unsupported => GS2_HEADER,
            ClientBinding::SupportedButUnused => GS2_HEADER_SUPPORTED_UNUSED,
            ClientBinding::TlsExporter(_) => GS2_HEADER_TLS_EXPORTER,
        }
    }
}

/// What the client asked for, for the server to check against the method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestedBinding {
    /// `n`
    None,
    /// `y`: the client supports binding and believes the server does not
    SupportedButUnused,
    /// `p=tls-exporter`
    TlsExporter,
}

type HmacSha256 = Hmac<Sha256>;

fn hmac(key: &[u8], message: &[u8]) -> Key {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

fn sha256(data: &[u8]) -> Key {
    Sha256::digest(data).into()
}

/// `SaltedPassword := Hi(Normalize(password), salt, i)`, with the password
/// prepared by SASLprep (RFC 4013) when it can be, and taken as it is when
/// SASLprep refuses it, as other implementations do.
pub fn salted_password(password: &str, salt: &[u8], iterations: u32) -> Key {
    let mut prepared = stringprep::saslprep(password)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_else(|_| password.to_owned());
    let key = pbkdf2::pbkdf2_hmac_array::<Sha256, KEY_LEN>(prepared.as_bytes(), salt, iterations);
    prepared.zeroize();
    key
}

/// `ClientKey := HMAC(SaltedPassword, "Client Key")`
pub fn client_key(salted_password: &Key) -> Key {
    hmac(salted_password, b"Client Key")
}

/// `ServerKey := HMAC(SaltedPassword, "Server Key")`
pub fn server_key(salted_password: &Key) -> Key {
    hmac(salted_password, b"Server Key")
}

/// `StoredKey := H(ClientKey)`
pub fn stored_key(client_key: &Key) -> Key {
    sha256(client_key)
}

/// Fills `buffer` from the operating system's random source.
fn random(buffer: &mut [u8]) -> Result<(), String> {
    getrandom::fill(buffer).map_err(|e| e.to_string())
}

fn random_nonce() -> Result<String, String> {
    let mut bytes = [0u8; NONCE_LEN];
    random(&mut bytes)?;
    Ok(STANDARD.encode(bytes))
}

/// What a server keeps to check a user's SCRAM-SHA-256 exchanges: enough to
/// verify a proof, nothing to make one. Written and read in the form of
/// RFC 5803, `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`,
/// base64 inside.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredCredentials {
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: Key,
    pub server_key: Key,
}

impl StoredCredentials {
    /// The credentials of `password` with this salt and iteration count.
    pub fn derive(password: &str, salt: &[u8], iterations: u32) -> Self {
        let mut salted = salted_password(password, salt, iterations);
        let mut ckey = client_key(&salted);
        let skey = stored_key(&ckey);
        let srvkey = server_key(&salted);
        ckey.zeroize();
        salted.zeroize();
        Self {
            salt: salt.to_vec(),
            iterations,
            stored_key: skey,
            server_key: srvkey,
        }
    }

    /// The credentials of `password` with a fresh random salt.
    pub fn generate(password: &str, iterations: u32) -> Result<Self, Error> {
        let mut salt = [0u8; SALT_LEN];
        random(&mut salt).map_err(Error::Random)?;
        Ok(Self::derive(password, &salt, iterations))
    }

    /// Stand-in credentials for a user the server does not know, so its
    /// first message looks as it would for a known one: the same
    /// `username` and `secret` give the same salt, and no password gives
    /// the keys. `secret` must stay the server's.
    pub fn decoy(secret: &[u8], username: &str, iterations: u32) -> Self {
        let derive = |purpose: &str| hmac(secret, format!("{purpose}\0{username}").as_bytes());
        Self {
            salt: derive("salt")[..SALT_LEN].to_vec(),
            iterations,
            stored_key: derive("stored key"),
            server_key: derive("server key"),
        }
    }
}

impl Drop for StoredCredentials {
    fn drop(&mut self) {
        self.stored_key.zeroize();
        self.server_key.zeroize();
    }
}

impl fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredentials")
            .field("iterations", &self.iterations)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for StoredCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{MECHANISM}${}:{}${}:{}",
            self.iterations,
            STANDARD.encode(&self.salt),
            STANDARD.encode(self.stored_key),
            STANDARD.encode(self.server_key)
        )
    }
}

/// Why stored credentials do not parse. It never repeats the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidCredentials(&'static str);

impl fmt::Display for InvalidCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InvalidCredentials {}

impl FromStr for StoredCredentials {
    type Err = InvalidCredentials;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = InvalidCredentials;
        let rest = text
            .strip_prefix(MECHANISM)
            .and_then(|rest| rest.strip_prefix('$'))
            .ok_or(invalid("SCRAM credentials start with `SCRAM-SHA-256$`"))?;
        let (parameters, keys) = rest.split_once('$').ok_or(invalid(
            "SCRAM credentials have the form \
             `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`",
        ))?;
        let (iterations, salt) = parameters
            .split_once(':')
            .ok_or(invalid("SCRAM credentials lack the salt"))?;
        let (stored_key, server_key) = keys
            .split_once(':')
            .ok_or(invalid("SCRAM credentials lack the ServerKey"))?;
        let iterations = parse_posit_number(iterations).ok_or(invalid(
            "the SCRAM iteration count is not a positive number",
        ))?;
        let salt = STANDARD
            .decode(salt)
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or(invalid("the SCRAM salt is not base64"))?;
        let key = |text: &str| -> Option<Key> { STANDARD.decode(text).ok()?.try_into().ok() };
        match (key(stored_key), key(server_key)) {
            (Some(stored_key), Some(server_key)) => Ok(Self {
                salt,
                iterations,
                stored_key,
                server_key,
            }),
            _ => Err(invalid("a SCRAM key is not 32 bytes of base64")),
        }
    }
}

/// `user` as a `saslname`, with `,` and `=` escaped.
fn escape_username(username: &str) -> String {
    username.replace('=', "=3D").replace(',', "=2C")
}

/// `name` prepared with SASLprep, or None if it is refused or left empty.
pub fn prepare_username(name: &str) -> Option<String> {
    stringprep::saslprep(name)
        .ok()
        .map(|prepared| prepared.into_owned())
        .filter(|prepared| !prepared.is_empty())
}

/// A `saslname` back as the user name, or None if an `=` escapes anything
/// else.
fn unescape_username(name: &str) -> Option<String> {
    let mut username = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find('=') {
        username.push_str(&rest[..at]);
        let escaped = rest.get(at..at + 3)?;
        username.push(match escaped {
            "=2C" => ',',
            "=3D" => '=',
            _ => return None,
        });
        rest = &rest[at + 3..];
    }
    username.push_str(rest);
    Some(username)
}

/// The `name=value` attributes of a message, in order.
fn attributes(message: &str) -> Option<Vec<(char, &str)>> {
    message
        .split(',')
        .map(|attribute| {
            let mut chars = attribute.chars();
            let name = chars.next().filter(char::is_ascii_alphabetic)?;
            Some((name, chars.as_str().strip_prefix('=')?))
        })
        .collect()
}

/// Nonces are printable ASCII without `,`.
fn valid_nonce(nonce: &str) -> bool {
    !nonce.is_empty()
        && nonce
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b',')
}

/// RFC 5802 `posit-number = %x31-39 *DIGIT` (no leading `+` or `0`).
fn parse_posit_number(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'1'..=b'9') {
        return None;
    }
    if !bytes[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    text.parse().ok()
}

/// Checks trailing optional extension attributes: rejects mandatory `m=`
/// extensions and duplicate core attribute names.
fn check_extensions(extensions: &[(char, &str)], forbidden: &[char]) -> Result<(), &'static str> {
    for &(name, _) in extensions {
        if name == 'm' {
            return Err("mandatory extension is not supported");
        }
        if forbidden.contains(&name) {
            return Err("duplicate SCRAM attribute");
        }
    }
    Ok(())
}

/// A failure on the client's side of an exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The server's message does not follow RFC 5802.
    Malformed(&'static str),
    /// The server refused the exchange with this `server-error-value`.
    Server(String),
    /// The server's nonce does not extend the client's.
    NonceMismatch,
    /// The server asks for fewer than [`MIN_ITERATIONS`].
    TooFewIterations(u32),
    /// The server asks for more than [`MAX_ITERATIONS`].
    TooManyIterations(u32),
    /// The server's signature is missing or does not prove it knows the
    /// credentials.
    InvalidServerSignature,
    /// A message arrived when the exchange did not expect one.
    OutOfOrder,
    /// The operating system's random source failed.
    Random(String),
    /// SASLprep refuses the user name, or leaves it empty.
    InvalidUsername,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Malformed(what) => write!(f, "malformed SCRAM message from the server: {what}"),
            Error::Server(error) => write!(f, "the server refused SCRAM authentication: {error}"),
            Error::InvalidUsername => f.write_str("the user name is not valid for SCRAM"),
            Error::NonceMismatch => f.write_str("the server's SCRAM nonce does not extend ours"),
            Error::TooFewIterations(i) => write!(
                f,
                "the server asks for {i} SCRAM iterations, fewer than the {MIN_ITERATIONS} allowed"
            ),
            Error::TooManyIterations(i) => write!(
                f,
                "the server asks for {i} SCRAM iterations, more than the {MAX_ITERATIONS} allowed"
            ),
            Error::InvalidServerSignature => {
                f.write_str("the server did not prove it knows the SCRAM credentials")
            }
            Error::OutOfOrder => f.write_str("SCRAM message out of order"),
            Error::Random(e) => write!(f, "no random nonce: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// The client's side of SCRAM-SHA-256 and SCRAM-SHA-256-PLUS exchanges.
///
/// Each exchange is [`start`](Self::start), [`respond`](Self::respond) to
/// the server's first message, then [`finish`](Self::finish) with its
/// final one, which proves the server knows the credentials. The client
/// keeps the salted password of the last verified exchange, so the next one
/// with the same salt and iteration count skips PBKDF2.
#[derive(Clone)]
pub struct ScramClient {
    username: String,
    password: String,
    salted: Option<(Vec<u8>, u32, Key)>,
    binding: ClientBinding,
    state: ClientState,
}

impl Drop for ScramClient {
    fn drop(&mut self) {
        self.password.zeroize();
        if let Some((_, _, ref mut key)) = self.salted {
            key.zeroize();
        }
    }
}

#[derive(Clone)]
enum ClientState {
    Idle,
    SentFirst {
        nonce: String,
        first_bare: String,
        binding: ClientBinding,
    },
    SentFinal {
        server_signature: Key,
        pending_salted: Option<(Vec<u8>, u32, Key)>,
    },
}

impl Drop for ClientState {
    fn drop(&mut self) {
        if let ClientState::SentFinal {
            server_signature,
            pending_salted,
        } = self
        {
            server_signature.zeroize();
            if let Some((_, _, ref mut key)) = pending_salted {
                key.zeroize();
            }
        }
    }
}

impl fmt::Debug for ScramClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScramClient")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

impl ScramClient {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
            salted: None,
            binding: ClientBinding::Unsupported,
            state: ClientState::Idle,
        }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// The binding of the next exchange; `Unsupported` by default.
    pub fn set_binding(&mut self, binding: ClientBinding) {
        self.binding = binding;
    }

    /// Begins an exchange with a random nonce: the `client-first-message`.
    pub fn start(&mut self) -> Result<String, Error> {
        let nonce = random_nonce().map_err(Error::Random)?;
        self.start_with_nonce(&nonce)
    }

    /// Begins an exchange with `nonce`, which must be printable ASCII
    /// without `,` and never used before. For tests; use
    /// [`start`](Self::start).
    pub fn start_with_nonce(&mut self, nonce: &str) -> Result<String, Error> {
        if !valid_nonce(nonce) {
            return Err(Error::Malformed("the client nonce is not valid"));
        }
        let username = prepare_username(&self.username).ok_or(Error::InvalidUsername)?;
        let first_bare = format!("n={},r={nonce}", escape_username(&username));
        let binding = self.binding.clone();
        let message = format!("{}{first_bare}", binding.gs2_header());
        self.state = ClientState::SentFirst {
            nonce: nonce.to_string(),
            first_bare,
            binding,
        };
        Ok(message)
    }

    /// Answers the `server-first-message` with the
    /// `client-final-message`, holding the proof.
    pub fn respond(&mut self, server_first: &[u8]) -> Result<String, Error> {
        let prev_state = std::mem::replace(&mut self.state, ClientState::Idle);
        let ClientState::SentFirst {
            ref nonce,
            ref first_bare,
            ref binding,
        } = prev_state
        else {
            return Err(Error::OutOfOrder);
        };
        let server_first = std::str::from_utf8(server_first)
            .map_err(|_| Error::Malformed("the server's first message is not UTF-8"))?;
        if let Some(error) = server_first.strip_prefix("e=") {
            return Err(Error::Server(error.to_string()));
        }
        let attributes = attributes(server_first).ok_or(Error::Malformed(
            "the server's first message is not attributes",
        ))?;
        let (combined, salt, iterations, rest) = match attributes.as_slice() {
            [('m', _), ..] => {
                return Err(Error::Malformed("the server requires an extension"));
            }
            [('r', combined), ('s', salt), ('i', iterations), rest @ ..] => {
                (combined, salt, iterations, rest)
            }
            _ => {
                return Err(Error::Malformed(
                    "the server's first message lacks the nonce, salt or iteration count",
                ))
            }
        };
        check_extensions(rest, &['r', 's', 'i']).map_err(Error::Malformed)?;
        if !combined.starts_with(nonce.as_str())
            || combined.len() == nonce.len()
            || !valid_nonce(combined)
        {
            return Err(Error::NonceMismatch);
        }
        let salt = STANDARD
            .decode(salt)
            .map_err(|_| Error::Malformed("the salt is not base64"))?;
        if salt.is_empty() {
            return Err(Error::Malformed("the salt is empty"));
        }
        let iterations = parse_posit_number(iterations)
            .ok_or(Error::Malformed("the iteration count is not a number"))?;
        if iterations < MIN_ITERATIONS {
            return Err(Error::TooFewIterations(iterations));
        }
        if iterations > MAX_ITERATIONS {
            return Err(Error::TooManyIterations(iterations));
        }

        let (mut salted, pending_salted) = match &self.salted {
            Some((s, i, key)) if *s == salt && *i == iterations => (*key, None),
            _ => {
                let key = salted_password(&self.password, &salt, iterations);
                (key, Some((salt, iterations, key)))
            }
        };
        let mut ckey = client_key(&salted);
        let without_proof = format!("c={},r={combined}", binding.channel_binding());
        let auth_message = format!("{first_bare},{server_first},{without_proof}");
        let mut signature = hmac(&stored_key(&ckey), auth_message.as_bytes());
        let mut proof: Vec<u8> = ckey.iter().zip(signature).map(|(k, s)| k ^ s).collect();
        let encoded_proof = STANDARD.encode(&proof);
        let mut srvkey = server_key(&salted);
        let server_signature = hmac(&srvkey, auth_message.as_bytes());
        ckey.zeroize();
        signature.zeroize();
        proof.zeroize();
        srvkey.zeroize();
        salted.zeroize();
        self.state = ClientState::SentFinal {
            server_signature,
            pending_salted,
        };
        Ok(format!("{without_proof},p={encoded_proof}"))
    }

    /// Checks the `server-final-message`: Ok only if it carries the
    /// signature that proves the server knows the credentials.
    pub fn finish(&mut self, server_final: &[u8]) -> Result<(), Error> {
        let mut prev_state = std::mem::replace(&mut self.state, ClientState::Idle);
        let ClientState::SentFinal {
            ref server_signature,
            ref mut pending_salted,
        } = prev_state
        else {
            return Err(Error::OutOfOrder);
        };
        let server_final = std::str::from_utf8(server_final)
            .map_err(|_| Error::Malformed("the server's final message is not UTF-8"))?;
        let Some(attrs) = attributes(server_final) else {
            return Err(Error::InvalidServerSignature);
        };
        match attrs.as_slice() {
            [('e', error), rest @ ..] => {
                if check_extensions(rest, &['e', 'v']).is_err() {
                    Err(Error::Malformed("malformed server-final attributes"))
                } else {
                    Err(Error::Server((*error).to_string()))
                }
            }
            [('v', verifier), rest @ ..] => {
                if check_extensions(rest, &['e', 'v']).is_err() {
                    Err(Error::Malformed("malformed server-final attributes"))
                } else {
                    let given = STANDARD.decode(verifier).unwrap_or_default();
                    if bool::from(given.ct_eq(server_signature)) {
                        if let Some(cached) = pending_salted.take() {
                            if let Some((_, _, ref mut old)) = self.salted {
                                old.zeroize();
                            }
                            self.salted = Some(cached);
                        }
                        Ok(())
                    } else {
                        Err(Error::InvalidServerSignature)
                    }
                }
            }
            _ => Err(Error::InvalidServerSignature),
        }
    }
}

/// Why a server refuses an exchange, with the `server-error-value` of
/// RFC 5802 as its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerError {
    InvalidEncoding,
    ExtensionsNotSupported,
    InvalidProof,
    ChannelBindingsDontMatch,
    /// The client requires channel binding, and the connection has no
    /// channel binding data.
    ChannelBindingNotSupported,
    /// The client asked for a channel binding type other than
    /// `tls-exporter`.
    UnsupportedChannelBindingType,
    /// The client believes the server has no channel binding, which it has.
    ServerDoesOfferChannelBinding,
    InvalidUsernameEncoding,
    /// The random source failed.
    NoResources,
    OtherError,
}

impl ServerError {
    /// The `server-error-value`.
    pub fn as_str(&self) -> &'static str {
        match self {
            ServerError::InvalidEncoding => "invalid-encoding",
            ServerError::ExtensionsNotSupported => "extensions-not-supported",
            ServerError::InvalidProof => "invalid-proof",
            ServerError::ChannelBindingsDontMatch => "channel-bindings-dont-match",
            ServerError::ChannelBindingNotSupported => "channel-binding-not-supported",
            ServerError::UnsupportedChannelBindingType => "unsupported-channel-binding-type",
            ServerError::ServerDoesOfferChannelBinding => "server-does-offer-channel-binding",
            ServerError::InvalidUsernameEncoding => "invalid-username-encoding",
            ServerError::NoResources => "no-resources",
            ServerError::OtherError => "other-error",
        }
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for ServerError {}

/// A client's first message, parsed by the server, which looks the user
/// up before answering it with [`respond`](Self::respond).
#[derive(Debug, Clone)]
pub struct ClientFirst {
    gs2_header: String,
    username: String,
    nonce: String,
    bare: String,
}

impl ClientFirst {
    pub fn parse(message: &[u8]) -> Result<Self, ServerError> {
        let message = std::str::from_utf8(message).map_err(|_| ServerError::InvalidEncoding)?;
        let mut parts = message.splitn(3, ',');
        let (Some(flag), Some(authzid), Some(bare)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(ServerError::InvalidEncoding);
        };
        match flag {
            // A client that could bind channels but believes the server
            // can't is right
            "n" | "y" | "p=tls-exporter" => {}
            _ if flag.starts_with("p=") => return Err(ServerError::UnsupportedChannelBindingType),
            _ => return Err(ServerError::InvalidEncoding),
        }
        let attributes = attributes(bare).ok_or(ServerError::InvalidEncoding)?;
        let (name, nonce, rest) = match attributes.as_slice() {
            [('m', _), ..] => return Err(ServerError::ExtensionsNotSupported),
            [('n', name), ('r', nonce), rest @ ..] => (name, nonce, rest),
            _ => return Err(ServerError::InvalidEncoding),
        };
        for &(attr, _) in rest {
            if attr == 'm' {
                return Err(ServerError::ExtensionsNotSupported);
            }
            if matches!(attr, 'n' | 'r') {
                return Err(ServerError::InvalidEncoding);
            }
        }
        let username = unescape_username(name)
            .and_then(|u| prepare_username(&u))
            .ok_or(ServerError::InvalidUsernameEncoding)?;
        // Logging in as someone else is not offered
        if !authzid.is_empty() {
            let authzid = authzid
                .strip_prefix("a=")
                .and_then(unescape_username)
                .and_then(|a| prepare_username(&a))
                .ok_or(ServerError::InvalidEncoding)?;
            if authzid != username {
                return Err(ServerError::OtherError);
            }
        }
        if !valid_nonce(nonce) {
            return Err(ServerError::InvalidEncoding);
        }
        Ok(Self {
            gs2_header: format!("{flag},{authzid},"),
            username,
            nonce: nonce.to_string(),
            bare: bare.to_string(),
        })
    }

    /// What the client asked for.
    pub fn binding(&self) -> RequestedBinding {
        match self.gs2_header.as_bytes()[0] {
            b'n' => RequestedBinding::None,
            b'y' => RequestedBinding::SupportedButUnused,
            _ => RequestedBinding::TlsExporter,
        }
    }

    /// The user the client logs in as.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The `server-first-message` for `credentials`, with a random nonce,
    /// and the state that checks the client's proof.
    /// `exporter` is the connection's tls-exporter data, when it has any.
    pub fn respond(
        self,
        credentials: &StoredCredentials,
        exporter: Option<&[u8; TLS_EXPORTER_LEN]>,
    ) -> Result<(String, AwaitingProof), ServerError> {
        let nonce = random_nonce().map_err(|_| ServerError::NoResources)?;
        self.respond_with_nonce(credentials, &nonce, exporter)
    }

    /// As [`respond`](Self::respond), with `nonce` as the server's part of
    /// the nonce. For tests.
    pub fn respond_with_nonce(
        self,
        credentials: &StoredCredentials,
        nonce: &str,
        exporter: Option<&[u8; TLS_EXPORTER_LEN]>,
    ) -> Result<(String, AwaitingProof), ServerError> {
        if !valid_nonce(nonce) {
            return Err(ServerError::InvalidEncoding);
        }
        let mut cbind = self.gs2_header.clone().into_bytes();
        match (self.binding(), exporter) {
            (RequestedBinding::TlsExporter, None) => {
                return Err(ServerError::ChannelBindingNotSupported)
            }
            (RequestedBinding::TlsExporter, Some(data)) => cbind.extend_from_slice(data),
            (RequestedBinding::SupportedButUnused, Some(_)) => {
                return Err(ServerError::ServerDoesOfferChannelBinding)
            }
            _ => {}
        }
        let combined = format!("{}{nonce}", self.nonce);
        let server_first = format!(
            "r={combined},s={},i={}",
            STANDARD.encode(&credentials.salt),
            credentials.iterations
        );
        let channel_binding = STANDARD.encode(&cbind);
        cbind.zeroize();
        let awaiting = AwaitingProof {
            channel_binding,
            nonce: combined,
            auth_prefix: format!("{},{server_first}", self.bare),
            stored_key: credentials.stored_key,
            server_key: credentials.server_key,
        };
        Ok((server_first, awaiting))
    }
}

/// The server, having sent its first message, waits for the client's proof.
pub struct AwaitingProof {
    channel_binding: String,
    nonce: String,
    /// `client-first-message-bare + "," + server-first-message`
    auth_prefix: String,
    stored_key: Key,
    server_key: Key,
}

impl Drop for AwaitingProof {
    fn drop(&mut self) {
        self.channel_binding.zeroize();
        self.stored_key.zeroize();
        self.server_key.zeroize();
    }
}

impl fmt::Debug for AwaitingProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwaitingProof").finish_non_exhaustive()
    }
}

impl AwaitingProof {
    /// Checks the `client-final-message`; Ok holds the
    /// `server-final-message`, with the signature that proves the server
    /// knows the credentials.
    pub fn verify(self, client_final: &[u8]) -> Result<String, ServerError> {
        let client_final =
            std::str::from_utf8(client_final).map_err(|_| ServerError::InvalidEncoding)?;
        let (without_proof, proof) = client_final
            .rsplit_once(",p=")
            .ok_or(ServerError::InvalidEncoding)?;
        let attributes = attributes(without_proof).ok_or(ServerError::InvalidEncoding)?;
        let [('c', channel_binding), ('r', nonce), rest @ ..] = attributes.as_slice() else {
            return Err(ServerError::InvalidEncoding);
        };
        for &(attr, _) in rest {
            if attr == 'm' {
                return Err(ServerError::ExtensionsNotSupported);
            }
            if matches!(attr, 'c' | 'r' | 'p') {
                return Err(ServerError::InvalidEncoding);
            }
        }
        if !bool::from(
            channel_binding
                .as_bytes()
                .ct_eq(self.channel_binding.as_bytes()),
        ) {
            return Err(ServerError::ChannelBindingsDontMatch);
        }
        if *nonce != self.nonce {
            return Err(ServerError::OtherError);
        }
        let mut proof: Key = STANDARD
            .decode(proof)
            .ok()
            .and_then(|p| p.try_into().ok())
            .ok_or(ServerError::InvalidEncoding)?;

        let auth_message = format!("{},{without_proof}", self.auth_prefix);
        let mut signature = hmac(&self.stored_key, auth_message.as_bytes());
        let mut client_key = [0u8; KEY_LEN];
        for (key, (p, s)) in client_key.iter_mut().zip(proof.iter().zip(signature)) {
            *key = p ^ s;
        }
        let valid = bool::from(stored_key(&client_key).ct_eq(&self.stored_key));
        proof.zeroize();
        signature.zeroize();
        client_key.zeroize();
        if !valid {
            return Err(ServerError::InvalidProof);
        }
        let server_signature = hmac(&self.server_key, auth_message.as_bytes());
        Ok(format!("v={}", STANDARD.encode(server_signature)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7677, section 3
    const CLIENT_NONCE: &str = "rOprNGfwEbeRWgbNEkqO";
    const SERVER_NONCE: &str = "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
    const CLIENT_FIRST: &str = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
    const SERVER_FIRST: &str =
        "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    const CLIENT_FINAL: &str = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                                p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
    const SERVER_FINAL: &str = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";

    fn rfc_credentials() -> StoredCredentials {
        let salt = STANDARD.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        StoredCredentials::derive("pencil", &salt, 4096)
    }

    #[test]
    fn client_follows_the_rfc_7677_example() {
        let mut client = ScramClient::new("user", "pencil");
        assert_eq!(client.start_with_nonce(CLIENT_NONCE).unwrap(), CLIENT_FIRST);
        assert_eq!(
            client.respond(SERVER_FIRST.as_bytes()).unwrap(),
            CLIENT_FINAL
        );
        client.finish(SERVER_FINAL.as_bytes()).unwrap();
    }

    #[test]
    fn server_follows_the_rfc_7677_example() {
        let first = ClientFirst::parse(CLIENT_FIRST.as_bytes()).unwrap();
        assert_eq!(first.username(), "user");
        let (server_first, awaiting) = first
            .respond_with_nonce(&rfc_credentials(), SERVER_NONCE, None)
            .unwrap();
        assert_eq!(server_first, SERVER_FIRST);
        assert_eq!(
            awaiting.verify(CLIENT_FINAL.as_bytes()).unwrap(),
            SERVER_FINAL
        );
    }

    #[test]
    fn a_wrong_password_fails_at_the_proof() {
        let mut client = ScramClient::new("user", "pen");
        let first = ClientFirst::parse(client.start().unwrap().as_bytes()).unwrap();
        let (server_first, awaiting) = first.respond(&rfc_credentials(), None).unwrap();
        let client_final = client.respond(server_first.as_bytes()).unwrap();
        assert_eq!(
            awaiting.verify(client_final.as_bytes()).unwrap_err(),
            ServerError::InvalidProof
        );
    }

    #[test]
    fn a_decoy_is_stable_per_user_and_secret_and_matches_no_password() {
        let decoy = StoredCredentials::decoy(b"secret", "nobody", 4096);
        assert_eq!(decoy, StoredCredentials::decoy(b"secret", "nobody", 4096));
        assert_ne!(
            decoy.salt,
            StoredCredentials::decoy(b"secret", "other", 4096).salt
        );
        assert_ne!(
            decoy.salt,
            StoredCredentials::decoy(b"other", "nobody", 4096).salt
        );
        assert_eq!(decoy.salt.len(), SALT_LEN);

        let mut client = ScramClient::new("nobody", "");
        let first = ClientFirst::parse(client.start().unwrap().as_bytes()).unwrap();
        let (server_first, awaiting) = first.respond(&decoy, None).unwrap();
        let client_final = client.respond(server_first.as_bytes()).unwrap();
        assert_eq!(
            awaiting.verify(client_final.as_bytes()).unwrap_err(),
            ServerError::InvalidProof
        );
    }

    #[test]
    fn the_client_rejects_a_wrong_or_missing_server_signature() {
        for server_final in [
            "v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4",
            "v=",
            "x=1",
            "",
        ] {
            let mut client = ScramClient::new("user", "pencil");
            client.start_with_nonce(CLIENT_NONCE).unwrap();
            client.respond(SERVER_FIRST.as_bytes()).unwrap();
            assert_eq!(
                client.finish(server_final.as_bytes()).unwrap_err(),
                Error::InvalidServerSignature,
                "{server_final:?}"
            );
        }
        let mut client = ScramClient::new("user", "pencil");
        client.start_with_nonce(CLIENT_NONCE).unwrap();
        client.respond(SERVER_FIRST.as_bytes()).unwrap();
        assert_eq!(
            client.finish(b"e=invalid-proof").unwrap_err(),
            Error::Server("invalid-proof".into())
        );
        // Accepted without the exchange having run
        let mut client = ScramClient::new("user", "pencil");
        client.start_with_nonce(CLIENT_NONCE).unwrap();
        assert_eq!(
            client.finish(SERVER_FINAL.as_bytes()).unwrap_err(),
            Error::OutOfOrder
        );
    }

    #[test]
    fn the_client_checks_the_server_first_message() {
        let respond = |server_first: &str| {
            let mut client = ScramClient::new("user", "pencil");
            client.start_with_nonce(CLIENT_NONCE).unwrap();
            client.respond(server_first.as_bytes())
        };
        assert_eq!(
            respond("r=someoneelse,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096").unwrap_err(),
            Error::NonceMismatch
        );
        assert_eq!(
            respond("r=rOprNGfwEbeRWgbNEkqO,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096").unwrap_err(),
            Error::NonceMismatch
        );
        assert_eq!(
            respond("r=rOprNGfwEbeRWgbNEkqOx,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4095").unwrap_err(),
            Error::TooFewIterations(4095)
        );
        assert!(matches!(
            respond("m=x,r=rOprNGfwEbeRWgbNEkqOx,s=c2FsdA==,i=4096"),
            Err(Error::Malformed(_))
        ));
        assert!(matches!(
            respond("r=rOprNGfwEbeRWgbNEkqOx,i=4096"),
            Err(Error::Malformed(_))
        ));
        assert_eq!(
            respond("e=unknown-user").unwrap_err(),
            Error::Server("unknown-user".into())
        );
    }

    #[test]
    fn the_salted_password_is_reused_for_the_same_salt_and_count() {
        let mut client = ScramClient::new("user", "pencil");
        client.start_with_nonce(CLIENT_NONCE).unwrap();
        client.respond(SERVER_FIRST.as_bytes()).unwrap();
        // Not cached until the server proves it knows the credentials
        assert!(client.salted.is_none());
        client.finish(SERVER_FINAL.as_bytes()).unwrap();
        let cached = client.salted.clone().unwrap();
        // Another password would give another proof, unless the cache is used
        client.password = "other".into();
        client.start_with_nonce(CLIENT_NONCE).unwrap();
        assert_eq!(
            client.respond(SERVER_FIRST.as_bytes()).unwrap(),
            CLIENT_FINAL
        );
        assert_eq!(client.salted.clone().unwrap(), cached);
    }

    #[test]
    fn scram_rejects_excessive_iterations_abnf_violations_and_trailing_errors() {
        let respond = |server_first: &str| {
            let mut client = ScramClient::new("user", "pencil");
            client.start_with_nonce(CLIENT_NONCE).unwrap();
            client.respond(server_first.as_bytes())
        };
        assert_eq!(
            respond(&format!(
                "r=rOprNGfwEbeRWgbNEkqOx,s=W22ZaJ0SNY7soEsUEjb6gQ==,i={}",
                MAX_ITERATIONS + 1
            ))
            .unwrap_err(),
            Error::TooManyIterations(MAX_ITERATIONS + 1)
        );
        for bad in [
            "r=rOprNGfwEbeRWgbNEkqOx,s=,i=4096",
            "r=rOprNGfwEbeRWgbNEkqOx,s=c2FsdA==,i=+4096",
            "r=rOprNGfwEbeRWgbNEkqOx,s=c2FsdA==,i=04096",
            "r=rOprNGfwEbeRWgbNEkqOx,s=c2FsdA==,i=4096,m=ext",
        ] {
            assert!(matches!(respond(bad), Err(Error::Malformed(_))), "{bad}");
        }

        // Trailing e= or m= in server-final is refused
        for bad_final in [
            format!("{SERVER_FINAL},e=other-error"),
            format!("{SERVER_FINAL},m=ext"),
        ] {
            let mut client = ScramClient::new("user", "pencil");
            client.start_with_nonce(CLIENT_NONCE).unwrap();
            client.respond(SERVER_FIRST.as_bytes()).unwrap();
            assert!(
                matches!(
                    client.finish(bad_final.as_bytes()),
                    Err(Error::Malformed(_))
                ),
                "{bad_final}"
            );
        }

        // ClientBinding::SupportedButUnused produces y,, and triggers downgrade detection
        let mut client = ScramClient::new("user", "pencil");
        client.set_binding(ClientBinding::SupportedButUnused);
        let first = client.start_with_nonce("clientnonce").unwrap();
        assert!(first.starts_with("y,,n=user,"));
        // Changing binding mid-exchange does not affect the in-flight exchange
        client.set_binding(ClientBinding::Unsupported);
        let parsed = ClientFirst::parse(first.as_bytes()).unwrap();
        assert_eq!(parsed.binding(), RequestedBinding::SupportedButUnused);
        assert_eq!(
            parsed
                .clone()
                .respond_with_nonce(&rfc_credentials(), "servernonce", Some(&EXPORTER))
                .err(),
            Some(ServerError::ServerDoesOfferChannelBinding)
        );
        let (server_first, awaiting) = parsed
            .respond_with_nonce(&rfc_credentials(), "servernonce", None)
            .unwrap();
        let client_final = client.respond(server_first.as_bytes()).unwrap();
        assert!(client_final.starts_with("c=eSws,"));
        let server_final = awaiting.verify(client_final.as_bytes()).unwrap();
        client.finish(server_final.as_bytes()).unwrap();

        // Duplicate p= in client-final and late m= in client-first are rejected
        assert_eq!(
            ClientFirst::parse(b"n,,n=user,r=abc,m=ext").err(),
            Some(ServerError::ExtensionsNotSupported)
        );
        let first = ClientFirst::parse(CLIENT_FIRST.as_bytes()).unwrap();
        let (_, awaiting) = first
            .respond_with_nonce(&rfc_credentials(), SERVER_NONCE, None)
            .unwrap();
        let dup_p = format!(
            "c=biws,r={CLIENT_NONCE}{SERVER_NONCE},p=AAAA,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        assert_eq!(
            awaiting.verify(dup_p.as_bytes()),
            Err(ServerError::InvalidEncoding)
        );
    }

    const EXPORTER: [u8; TLS_EXPORTER_LEN] = [7; TLS_EXPORTER_LEN];

    fn bound_exchange(
        client_sees: [u8; TLS_EXPORTER_LEN],
        server_sees: Option<&[u8; TLS_EXPORTER_LEN]>,
    ) -> Result<(), ServerError> {
        let credentials = StoredCredentials::derive("pencil", b"salt", MIN_ITERATIONS);
        let mut client = ScramClient::new("user", "pencil");
        client.set_binding(ClientBinding::TlsExporter(client_sees));
        let first = client.start_with_nonce("clientnonce").unwrap();
        assert!(first.starts_with("p=tls-exporter,,n=user,"));
        let parsed = ClientFirst::parse(first.as_bytes())?;
        assert_eq!(parsed.binding(), RequestedBinding::TlsExporter);
        let (server_first, awaiting) =
            parsed.respond_with_nonce(&credentials, "servernonce", server_sees)?;
        let client_final = client.respond(server_first.as_bytes()).unwrap();
        let server_final = awaiting.verify(client_final.as_bytes())?;
        client.finish(server_final.as_bytes()).unwrap();
        Ok(())
    }

    #[test]
    fn a_bound_exchange_succeeds_when_both_ends_see_the_same_channel() {
        assert_eq!(bound_exchange(EXPORTER, Some(&EXPORTER)), Ok(()));
    }

    #[test]
    fn a_bound_exchange_fails_across_two_channels() {
        // What a man in the middle produces: each side has its own TLS session
        assert_eq!(
            bound_exchange(EXPORTER, Some(&[8; TLS_EXPORTER_LEN])),
            Err(ServerError::ChannelBindingsDontMatch)
        );
    }

    #[test]
    fn binding_needs_a_channel_and_a_known_type() {
        assert_eq!(
            bound_exchange(EXPORTER, None),
            Err(ServerError::ChannelBindingNotSupported)
        );
        assert_eq!(
            ClientFirst::parse(b"p=tls-unique,,n=user,r=abc").err(),
            Some(ServerError::UnsupportedChannelBindingType)
        );
    }

    #[test]
    fn a_client_told_there_is_no_binding_is_refused_where_there_is() {
        let credentials = StoredCredentials::derive("pencil", b"salt", MIN_ITERATIONS);
        let parsed = ClientFirst::parse(b"y,,n=user,r=abc").unwrap();
        assert_eq!(parsed.binding(), RequestedBinding::SupportedButUnused);
        assert_eq!(
            parsed
                .respond_with_nonce(&credentials, "s", Some(&EXPORTER))
                .err(),
            Some(ServerError::ServerDoesOfferChannelBinding)
        );
    }

    #[test]
    fn the_server_refuses_channel_binding_extensions_and_bad_names() {
        let parse = |message: &str| ClientFirst::parse(message.as_bytes()).map(|_| ());
        assert_eq!(
            parse("p=tls-server-end-point,,n=user,r=abc"),
            Err(ServerError::UnsupportedChannelBindingType)
        );
        assert_eq!(parse("y,,n=user,r=abc"), Ok(()));
        assert_eq!(
            parse("n,,m=ext,n=user,r=abc"),
            Err(ServerError::ExtensionsNotSupported)
        );
        assert_eq!(
            parse("n,,n=us=er,r=abc"),
            Err(ServerError::InvalidUsernameEncoding)
        );
        assert_eq!(
            parse("n,,n=,r=abc"),
            Err(ServerError::InvalidUsernameEncoding)
        );
        assert_eq!(parse("n,a=user,n=user,r=abc"), Ok(()));
        assert_eq!(
            parse("n,a=admin,n=user,r=abc"),
            Err(ServerError::OtherError)
        );
        assert_eq!(parse("n,,r=abc"), Err(ServerError::InvalidEncoding));
        assert_eq!(parse("n,,n=user,r=a,c"), Err(ServerError::InvalidEncoding));
        assert_eq!(parse("x,,n=user,r=abc"), Err(ServerError::InvalidEncoding));
        assert_eq!(parse("n,,n=user"), Err(ServerError::InvalidEncoding));
        assert_eq!(parse("n,n=user,r=abc"), Err(ServerError::InvalidEncoding));
    }

    #[test]
    fn user_names_are_escaped_both_ways() {
        let mut client = ScramClient::new("a,b=c", "pencil");
        let first = client.start_with_nonce(CLIENT_NONCE).unwrap();
        assert_eq!(first, "n,,n=a=2Cb=3Dc,r=rOprNGfwEbeRWgbNEkqO");
        assert_eq!(
            ClientFirst::parse(first.as_bytes()).unwrap().username(),
            "a,b=c"
        );
    }

    #[test]
    fn the_server_checks_the_client_final_message() {
        let verify = |client_final: &str| {
            let first = ClientFirst::parse(CLIENT_FIRST.as_bytes()).unwrap();
            let (_, awaiting) = first
                .respond_with_nonce(&rfc_credentials(), SERVER_NONCE, None)
                .unwrap();
            awaiting.verify(client_final.as_bytes())
        };
        let nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let proof = "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
        assert_eq!(
            verify(&format!("c=eSws,r={nonce},p={proof}")),
            Err(ServerError::ChannelBindingsDontMatch)
        );
        assert_eq!(
            verify(&format!("c=biws,r={nonce}x,p={proof}")),
            Err(ServerError::OtherError)
        );
        assert_eq!(
            verify(&format!("c=biws,r={nonce},p=AAAA")),
            Err(ServerError::InvalidEncoding)
        );
        assert_eq!(
            verify(&format!(
                "c=biws,r={nonce},p=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
            )),
            Err(ServerError::InvalidProof)
        );
        assert_eq!(
            verify(&format!("r={nonce},p={proof}")),
            Err(ServerError::InvalidEncoding)
        );
    }

    #[test]
    fn stored_credentials_round_trip_through_rfc_5803() {
        let credentials = rfc_credentials();
        let text = credentials.to_string();
        assert!(text.starts_with("SCRAM-SHA-256$4096:W22ZaJ0SNY7soEsUEjb6gQ==$"));
        assert_eq!(text.parse::<StoredCredentials>().unwrap(), credentials);
        for bad in [
            "",
            "SCRAM-SHA-1$4096:c2FsdA==$a:b",
            "SCRAM-SHA-256$4096:c2FsdA==",
            "SCRAM-SHA-256$0:c2FsdA==$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$4096:!!$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "SCRAM-SHA-256$4096:c2FsdA==$AAAA:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ] {
            let error = bad.parse::<StoredCredentials>().unwrap_err();
            assert!(!error.to_string().contains("c2FsdA"), "{bad}: {error}");
        }
        assert!(!format!("{credentials:?}").contains(&STANDARD.encode(credentials.stored_key)));
    }

    #[test]
    fn generated_credentials_have_fresh_salts() {
        let a = StoredCredentials::generate("pencil", MIN_ITERATIONS).unwrap();
        let b = StoredCredentials::generate("pencil", MIN_ITERATIONS).unwrap();
        assert_ne!(a.salt, b.salt);
        assert_eq!(a.salt.len(), SALT_LEN);
    }

    #[test]
    fn user_names_are_prepared_with_saslprep() {
        // U+2168 ROMAN NUMERAL NINE maps to "IX"; U+00AD SOFT HYPHEN maps to nothing
        let mut client = ScramClient::new("us\u{00AD}er\u{2168}", "pencil");
        let first = client.start_with_nonce("rOprNGfwEbeRWgbNEkqO").unwrap();
        assert_eq!(first, "n,,n=userIX,r=rOprNGfwEbeRWgbNEkqO");

        let parsed = ClientFirst::parse("n,,n=us\u{00AD}er\u{2168},r=abc".as_bytes()).unwrap();
        assert_eq!(parsed.username(), "userIX");
    }

    #[test]
    fn user_names_saslprep_refuses_fail_the_exchange() {
        // U+0007 is a prohibited control character
        let mut client = ScramClient::new("us\u{0007}er", "pencil");
        assert!(matches!(
            client.start_with_nonce("rOprNGfwEbeRWgbNEkqO"),
            Err(Error::InvalidUsername)
        ));
        assert_eq!(
            ClientFirst::parse("n,,n=us\u{0007}er,r=abc".as_bytes()).err(),
            Some(ServerError::InvalidUsernameEncoding)
        );
    }
}
