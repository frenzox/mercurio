#![doc = include_str!("../README.md")]
//!
//! # Features
//!
//! - `tls`: TLS connections, through rustls with the aws-lc-rs provider.
//!   On by default. Without it the TLS settings of [`ConnectOptions`] stay,
//!   but connecting with any of them fails with [`ClientError::Tls`], and
//!   plain TCP and Unix socket users don't build rustls and aws-lc.
//! - `websocket`: MQTT over WebSocket with
//!   [`ConnectOptions::websocket`], `ws://` or, with TLS, `wss://`. Off by
//!   default.
//! - `clap`: the `cli` module, with command-line arguments for connecting
//!   that tools can flatten into their own `clap` command. Off by default;
//!   turns `websocket` on, for its `--ws`.
#[cfg(feature = "clap")]
pub mod cli;
mod client;
mod connection;
mod error;
mod event;
mod options;
mod redirect;
mod scram;
#[cfg(feature = "tls")]
mod tls;
#[cfg(feature = "websocket")]
mod websocket;

pub use client::{MqttClient, PendingPublish};
pub use error::{ClientError, Result};
pub use event::{
    AckToken, ConnAckInfo, DisconnectReason, Event, Response, SubscribeResult, UnsubscribeResult,
};
pub use mercurio_packets::subscribe::{RetainHandling, SubscriptionOptions};
pub use options::{
    Authenticator, Backoff, ConnectOptions, MessageProperties, RequestOptions, Will,
    DEFAULT_MAX_PENDING_EVENTS, DEFAULT_MAX_PENDING_EVENT_BYTES,
};
pub use scram::ScramSha256;

// Types of the public API that come from other crates, so applications
// need no direct dependency on them
pub use bytes::Bytes;
pub use mercurio_core::error::{EncodeError, Error as PacketError};
pub use mercurio_core::protocol::ProtocolVersion;
pub use mercurio_core::qos::QoS;
pub use mercurio_core::reason::ReasonCode;
/// The TLS library, for [`ConnectOptions::tls_config`].
#[cfg(feature = "tls")]
pub use rustls;
