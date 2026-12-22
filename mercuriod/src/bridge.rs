//! Bridges: forward topics between this broker and others.
//!
//! A bridge is a pair of MQTT clients, one connected to this broker in
//! process and one to the remote broker. Each forwards what it receives
//! through the other. Subscriptions use No Local, so a message a bridge
//! forwarded is never sent back to it, and loops can't form even when a
//! topic goes both ways. MQTT 3.1.1 has no No Local, so with such a remote
//! broker the copies it echoes back are recognised and dropped instead.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use bytes::Bytes;
use mercurio_client::{
    AckToken, Backoff, ClientError, ConnectOptions, Event, MessageProperties, MqttClient,
    PendingPublish, ProtocolVersion, QoS, SubscriptionOptions, Will,
};
use mercurio_core::message::unix_millis;
use mercurio_core::topic::{topic_matches_filter, validate_subscribe_filter};
use mercurio_server::server::LocalConnector;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};

use crate::config::{BridgeConfig, BridgeProtocol, Direction};

/// Waits between attempts to connect, doubling from the first to the
/// second while attempts fail
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));

/// Messages a bridge takes from one side before the other accepted them:
/// the Receive Maximum it announces to each broker, and the most publishes
/// it has in flight in each direction
const IN_FLIGHT: u16 = 100;

/// Messages sent to an MQTT 3.1.1 remote broker remembered to recognise its
/// echo (as fixed 32-byte SHA-256 digests so large payloads are not retained)
// ponytail: a fixed window; an identical message published on the remote
// broker right after one was forwarded is taken for the echo and dropped
const ECHO_WINDOW: usize = 1000;

/// How long a remote link must stay up before reconnect backoff resets, so a
/// broker that disconnects right after SUBSCRIBE does not cause a tight loop.
const HEALTHY_UPTIME: Duration = Duration::from_secs(10);

fn echo_digest(topic: &str, payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((topic.len() as u64).to_be_bytes());
    hasher.update(topic.as_bytes());
    hasher.update(payload);
    hasher.finalize().into()
}

/// What one side subscribes to, and how the topics it receives are renamed
/// for the other side.
#[derive(Debug, PartialEq)]
struct Route {
    filter: String,
    qos: QoS,
    strip: String,
    add: String,
}

impl Route {
    fn rename(&self, topic: &str) -> Option<String> {
        let rest = topic.strip_prefix(&self.strip)?;
        Some(format!("{}{}", self.add, rest))
    }
}

/// The topic to forward `topic` to through `route`, if any. A remote
/// broker may send any topic with any subscription id, so only what the
/// route covers is forwarded, and nothing into this broker's own `$`
/// topics, such as `$CONTROL` commands.
fn forwarded_topic(route: Option<&Route>, topic: &str, outbound: bool) -> Option<String> {
    route
        .filter(|route| topic_matches_filter(topic, &route.filter))
        .and_then(|route| route.rename(topic))
        .filter(|renamed| outbound || !renamed.starts_with('$'))
}

/// The routes of the local side (outbound) and of the remote side (inbound).
fn routes(config: &BridgeConfig) -> Result<(Vec<Route>, Vec<Route>), String> {
    let mut outbound = Vec::new();
    let mut inbound = Vec::new();
    for topic in &config.topics {
        let qos = QoS::try_from(topic.qos).map_err(|n| {
            format!(
                "Bridge {}: invalid QoS {} for `{}`",
                config.name, n, topic.pattern
            )
        })?;
        for (field, prefix) in [
            ("local_prefix", &topic.local_prefix),
            ("remote_prefix", &topic.remote_prefix),
        ] {
            if prefix.contains(['+', '#', '\0']) {
                return Err(format!(
                    "Bridge {}: {field} `{prefix}` cannot contain wildcards or NUL",
                    config.name
                ));
            }
        }
        if topic.direction != Direction::In {
            let filter = format!("{}{}", topic.local_prefix, topic.pattern);
            validate_subscribe_filter(&filter).map_err(|e| {
                format!(
                    "Bridge {}: invalid outbound filter `{filter}`: {e}",
                    config.name
                )
            })?;
            outbound.push(Route {
                filter,
                qos,
                strip: topic.local_prefix.clone(),
                add: topic.remote_prefix.clone(),
            });
        }
        if topic.direction != Direction::Out {
            let filter = format!("{}{}", topic.remote_prefix, topic.pattern);
            validate_subscribe_filter(&filter).map_err(|e| {
                format!(
                    "Bridge {}: invalid inbound filter `{filter}`: {e}",
                    config.name
                )
            })?;
            inbound.push(Route {
                filter,
                qos,
                strip: topic.remote_prefix.clone(),
                add: topic.local_prefix.clone(),
            });
        }
    }
    Ok((outbound, inbound))
}

/// How a bridge's link to its remote broker stands, for `listBridges`. Its
/// task writes it only when the link comes up or goes down.
pub struct BridgeStatus {
    name: String,
    client_id: String,
    link: Mutex<Link>,
    /// Messages the remote broker accepted from this one
    forwarded_out: AtomicU64,
    /// Messages this broker accepted from the remote one
    forwarded_in: AtomicU64,
    /// Messages taken from either side and not forwarded: refused by the
    /// other side, or covered by no route
    dropped: AtomicU64,
}

struct Link {
    connected: bool,
    /// The remote broker's `host:port`, the last one while disconnected
    remote_address: Option<String>,
    /// Unix seconds since the link came up or went down, or since the
    /// bridge started before it first connected
    since: u64,
}

/// One entry of `listBridges`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeEntry {
    name: String,
    connected: bool,
    remote_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected_since: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disconnected_since: Option<u64>,
    /// Messages waiting in the bridge's session on this broker
    queued: usize,
    forwarded_out: u64,
    forwarded_in: u64,
    dropped: u64,
}

impl BridgeStatus {
    pub fn new(name: &str, client_id: &str) -> BridgeStatus {
        BridgeStatus {
            name: name.to_string(),
            client_id: client_id.to_string(),
            link: Mutex::new(Link {
                connected: false,
                remote_address: None,
                since: unix_millis() / 1000,
            }),
            forwarded_out: AtomicU64::new(0),
            forwarded_in: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// The bridge's client id, on this broker as on the remote one.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn entry(&self, queued: usize) -> BridgeEntry {
        let link = self.link.lock().unwrap();
        BridgeEntry {
            name: self.name.clone(),
            connected: link.connected,
            remote_address: link.remote_address.clone(),
            connected_since: link.connected.then_some(link.since),
            disconnected_since: (!link.connected).then_some(link.since),
            queued,
            forwarded_out: self.forwarded_out.load(Ordering::Relaxed),
            forwarded_in: self.forwarded_in.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }

    fn count_forwarded(&self, outbound: bool) {
        let counter = match outbound {
            true => &self.forwarded_out,
            false => &self.forwarded_in,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn count_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn set(&self, connected: bool, remote_address: Option<&str>) {
        let mut link = self.link.lock().unwrap();
        link.connected = connected;
        if let Some(address) = remote_address {
            link.remote_address = Some(address.to_string());
        }
        link.since = unix_millis() / 1000;
    }
}

/// Starts `bridge` in the background and returns the status it keeps up
/// to date. An unreachable remote broker is retried.
pub fn spawn(bridge: Bridge) -> Arc<BridgeStatus> {
    let status = Arc::clone(&bridge.status);
    tokio::spawn(bridge.run());
    status
}

/// The bridge `config` describes, ready to run over `local`. Its routes,
/// addresses and client options are checked, and its TLS files loaded,
/// without connecting, so `--check` and a start refuse the same
/// configurations.
pub fn prepare(config: &BridgeConfig, local: LocalConnector) -> Result<Bridge, String> {
    let (outbound, inbound) = routes(config)?;
    let client_id = config.client_id();
    let addresses = addresses(config)?;

    // Stays connected while the remote broker is unreachable, so messages
    // to forward wait in its queue meanwhile. The connector only fails
    // once this broker stopped.
    let broker_stopped = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&broker_stopped);
    let local_options = ConnectOptions::new("localhost", 0)
        .client_id(client_id.clone())
        .manual_acks(true)
        .receive_maximum(IN_FLIGHT)
        .connector(move || {
            let connected = local
                .connect()
                .inspect_err(|_| stopped.store(true, Ordering::Relaxed));
            std::future::ready(connected)
        });

    let protocol_version = match config.protocol_version {
        BridgeProtocol::Mqttv5 => ProtocolVersion::V5,
        BridgeProtocol::Mqttv311 => ProtocolVersion::V3_1_1,
    };
    let state_topic = config.notifications.then(|| config.notification_topic());
    // As mosquitto's notifications: the remote broker learns the link went
    // down from the will, since the bridge can't tell it then
    let remote_state_topic = state_topic
        .clone()
        .filter(|_| !config.notifications_local_only);
    let tls_active =
        config.tls.enabled || config.tls.ca_path.is_some() || config.tls.cert_path.is_some();
    let has_credentials = config.username.is_some() || config.password.is_some();
    if has_credentials && !tls_active {
        let non_loopback: Vec<&str> = addresses
            .iter()
            .map(|(host, _)| host.as_str())
            .filter(|host| {
                !host.eq_ignore_ascii_case("localhost")
                    && !host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
            .collect();
        if !non_loopback.is_empty() {
            warn!(
                "Bridge `{}` sends MQTT credentials in plaintext to non-loopback host(s) {}; \
                 enable [bridges.tls] (enabled = true, ca_path, or client cert) to protect \
                 credentials on untrusted networks",
                config.name,
                non_loopback.join(", ")
            );
        }
    }

    let remotes = addresses
        .into_iter()
        .map(|(host, port)| {
            let address = crate::address(&host, port);
            let mut options = ConnectOptions::new(host, port)
                .client_id(client_id.clone())
                .protocol_version(protocol_version)
                .keep_alive(config.keepalive)
                .clean_start(config.clean_start)
                .session_expiry(config.session_expiry)
                .manual_acks(true)
                .receive_maximum(IN_FLIGHT)
                .tls(config.tls.enabled);
            if let Some(topic) = &remote_state_topic {
                options = options.will(
                    Will::new(topic.clone(), "0")
                        .qos(QoS::AtLeastOnce)
                        .retain(true),
                );
            }
            if let Some(ca_path) = &config.tls.ca_path {
                options = options.ca_path(ca_path.clone());
            }
            if let (Some(cert), Some(key)) = (&config.tls.cert_path, &config.tls.key_path) {
                options = options.client_cert(cert.clone(), key.clone());
            }
            if let Some(username) = &config.username {
                options = options.username(username.clone());
            }
            if let Some(password) = &config.password {
                options = options.password(password.clone());
            }
            options
                .validate()
                .map_err(|e| format!("Bridge {}: {address}: {e}", config.name))?;
            Ok((address, options))
        })
        .collect::<Result<_, String>>()?;

    Ok(Bridge {
        status: Arc::new(BridgeStatus::new(&config.name, &client_id)),
        name: config.name.clone(),
        state_topic,
        remote_state_topic,
        echoes: (protocol_version == ProtocolVersion::V3_1_1).then(|| Mutex::new(VecDeque::new())),
        outbound,
        inbound,
        local_options,
        remotes,
        retry: Backoff::new(RETRY.0, RETRY.1),
        broker_stopped,
    })
}

/// The remote brokers to try, in order.
fn addresses(config: &BridgeConfig) -> Result<Vec<(String, u16)>, String> {
    if config.addresses.is_empty() {
        let host = config.host.clone().ok_or(format!(
            "Bridge {}: needs `host` or `addresses`",
            config.name
        ))?;
        if host.is_empty() || config.port == 0 {
            return Err(format!(
                "Bridge {}: invalid host `{host}` or port {}",
                config.name, config.port
            ));
        }
        return Ok(vec![(host, config.port)]);
    }
    config
        .addresses
        .iter()
        .map(|address| {
            let (host, port) = address
                .rsplit_once(':')
                .and_then(|(host, port)| {
                    Some((host, port.parse::<u16>().ok().filter(|p| *p != 0)?))
                })
                .ok_or(format!(
                    "Bridge {}: `{address}` is not host:port",
                    config.name
                ))?;
            let host = host.trim_start_matches('[').trim_end_matches(']');
            if host.is_empty() {
                return Err(format!(
                    "Bridge {}: `{address}` is missing a host",
                    config.name
                ));
            }
            Ok((host.to_string(), port))
        })
        .collect()
}

pub struct Bridge {
    status: Arc<BridgeStatus>,
    name: String,
    /// Where the bridge's state is published, `1` when connected
    state_topic: Option<String>,
    /// The same on the remote broker, when it gets the state too
    remote_state_topic: Option<String>,
    /// SHA-256 digests of recently forwarded messages that could echo back
    /// from an MQTT 3.1.1 remote broker
    echoes: Option<Mutex<VecDeque<[u8; 32]>>>,
    outbound: Vec<Route>,
    inbound: Vec<Route>,
    local_options: ConnectOptions,
    /// Each remote broker's address and options
    remotes: Vec<(String, ConnectOptions)>,
    /// Waits between attempts to connect, on either side
    retry: Backoff,
    broker_stopped: Arc<AtomicBool>,
}

/// A message taken from one side and not yet accepted by the other. It is
/// acknowledged to the side it came from only once the other has it, so a
/// lost connection on either side can't lose it.
struct Message {
    /// Renamed for the side it goes to
    topic: String,
    payload: Bytes,
    qos: QoS,
    retain: bool,
    properties: MessageProperties,
    ack: Option<AckToken>,
}

/// One direction of a bridge: the messages taken from its source and not
/// yet accepted by its destination, oldest first. It outlives the
/// forwarding, which a lost connection on the other direction cancels, so
/// the messages are sent again over the next connection.
#[derive(Default)]
struct Pipeline {
    messages: VecDeque<Message>,
    /// Acknowledgements owed to the source, in order. They are kept here
    /// until sent, since the forwarding may be cancelled at any await: an
    /// acknowledgement lost then would hold back every later one, and with
    /// them the source's Receive Maximum, for as long as its connection
    /// lasts.
    acks: VecDeque<AckToken>,
}

impl Pipeline {
    /// Drops all `AckToken`s belonging to a previous client connection so a
    /// freshly connected `MqttClient` (whose delivery/packet IDs start at 1)
    /// cannot accidentally acknowledge unrelated new messages.
    fn clear_acks(&mut self) {
        self.acks.clear();
        for message in &mut self.messages {
            message.ack = None;
        }
    }
}

/// Why forwarding in one direction stopped.
#[derive(Debug, PartialEq)]
enum Stop {
    /// The client messages come from closed
    SourceClosed,
    /// The client messages go to failed to take one
    DestinationFailed,
}

impl Bridge {
    /// Forwards messages through the remote brokers, trying them in turn,
    /// until this broker stops. This broker may also close the local
    /// connection, as when another client takes the bridge's client id;
    /// the bridge then connects again, still holding the messages it took
    /// for the remote broker.
    async fn run(self) {
        let mut remotes = self.remotes.iter().cycle();
        let mut outgoing = Pipeline::default();
        let mut retry = self.retry.clone();
        while let Some(local) = self.connect_locally().await {
            // What was published before may be stale, after a crash or a
            // lost connection
            self.notify(&local, "0").await;
            self.forward_through(&local, &mut remotes, &mut outgoing, &mut retry)
                .await;
            outgoing.clear_acks();
            if self.broker_stopped.load(Ordering::Relaxed) {
                break;
            }
            warn!("Bridge {}: connection to this broker lost", self.name);
        }
    }

    /// The local client, subscribed to the outbound routes, or `None` once
    /// this broker stopped.
    async fn connect_locally(&self) -> Option<MqttClient> {
        let mut retry = self.retry.clone();
        loop {
            match MqttClient::connect(self.local_options.clone()).await {
                Ok(local) if self.subscribe(&local, &self.outbound).await => return Some(local),
                Ok(_) => {}
                Err(e) => warn!("Bridge {}: connecting locally failed: {}", self.name, e),
            }
            if self.broker_stopped.load(Ordering::Relaxed) {
                return None;
            }
            tokio::time::sleep(retry.next_delay()).await;
        }
    }

    /// Forwards between `local` and the remote brokers until `local`
    /// closes. Messages for the remote brokers stay in `outgoing` until
    /// one accepts them.
    async fn forward_through<'a>(
        &self,
        local: &MqttClient,
        remotes: &mut impl Iterator<Item = &'a (String, ConnectOptions)>,
        outgoing: &mut Pipeline,
        retry: &mut Backoff,
    ) {
        for (address, options) in remotes {
            if self.broker_stopped.load(Ordering::Relaxed) {
                return;
            }
            let remote = match MqttClient::connect(options.clone()).await {
                Ok(remote) => remote,
                Err(e) => {
                    if self.broker_stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    let delay = retry.next_delay();
                    warn!(
                        "Bridge {}: connecting to {} failed, trying the next address in {:?}: {}",
                        self.name, address, delay, e
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
            };
            if self.subscribe(&remote, &self.inbound).await {
                info!("Bridge {} connected to {}", self.name, address);
                let connected_at = tokio::time::Instant::now();
                if let Some(echoes) = &self.echoes {
                    echoes.lock().unwrap().clear();
                }
                self.status.set(true, Some(address.as_str()));
                self.notify(local, "1").await;
                self.notify_remote(&remote, "1").await;
                // The remote broker sends unacknowledged messages again,
                // so those taken from it last time aren't kept
                let mut incoming = Pipeline::default();
                let local_closed = tokio::select! {
                    stop = self.forward(local, &remote, &self.outbound, true, outgoing) => {
                        stop == Stop::SourceClosed
                    }
                    stop = self.forward(&remote, local, &self.inbound, false, &mut incoming) => {
                        stop == Stop::DestinationFailed
                    }
                };
                if connected_at.elapsed() >= HEALTHY_UPTIME {
                    retry.reset();
                }
                self.status.set(false, None);
                if local_closed {
                    // A clean DISCONNECT discards the will
                    self.notify_remote(&remote, "0").await;
                    let _ = remote.disconnect().await;
                    return;
                }
                error!("Bridge {} lost its connection", self.name);
                self.notify(local, "0").await;
            }
            let _ = remote.disconnect().await;
            if self.broker_stopped.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(retry.next_delay()).await;
        }
    }

    async fn notify(&self, local: &MqttClient, state: &'static str) {
        if let Some(topic) = &self.state_topic {
            let _ = local
                .publish_with_retain(topic, state, QoS::AtLeastOnce, true)
                .await;
        }
    }

    async fn notify_remote(&self, remote: &MqttClient, state: &'static str) {
        if let Some(topic) = &self.remote_state_topic {
            if let Err(e) = remote
                .publish_with_retain(topic, state, QoS::AtLeastOnce, true)
                .await
            {
                warn!(
                    "Bridge {}: publishing its state on the remote broker failed: {}",
                    self.name, e
                );
            }
        }
    }

    /// Subscribes to every route, each tagged with its index plus one as
    /// subscription identifier where the broker supports them, so `forward`
    /// knows which route a message came through.
    async fn subscribe(&self, client: &MqttClient, routes: &[Route]) -> bool {
        for (index, route) in routes.iter().enumerate() {
            let options = SubscriptionOptions {
                qos: route.qos,
                no_local: true,
                retain_as_pub: true,
                ..Default::default()
            };
            let result = client
                .subscribe_with(&[(&route.filter, options)], Some(index as u32 + 1))
                .await;
            match result {
                Ok(results) if results.iter().all(|r| r.success) => {}
                Ok(results) => warn!(
                    "Bridge {}: subscription to `{}` refused: {:?}",
                    self.name, route.filter, results[0].reason
                ),
                Err(e) => {
                    error!(
                        "Bridge {}: subscribing to `{}` failed: {}",
                        self.name, route.filter, e
                    );
                    return false;
                }
            }
        }
        true
    }

    /// Forwards what `from` receives through `to`, `outbound` when `to` is
    /// the remote broker, until either fails. The messages `pipeline` holds
    /// from earlier go first. Up to `IN_FLIGHT` publishes are in flight at
    /// once, which `to` keeps within its broker's Receive Maximum, and each
    /// message is acknowledged to `from` once `to` has it, in order.
    async fn forward(
        &self,
        from: &MqttClient,
        to: &MqttClient,
        routes: &[Route],
        outbound: bool,
        pipeline: &mut Pipeline,
    ) -> Stop {
        let window = usize::from(IN_FLIGHT);
        // Publishes of the first messages of the pipeline, in order
        let mut started: VecDeque<PendingPublish> = VecDeque::new();
        loop {
            while let Some(token) = pipeline.acks.front() {
                let _ = from.ack(*token).await;
                pipeline.acks.pop_front();
            }
            // Start what the pipeline holds, as far as the window allows
            while started.len() < pipeline.messages.len() && started.len() < window {
                let message = &pipeline.messages[started.len()];
                let publish = to
                    .start_publish(
                        &message.topic,
                        message.payload.clone(),
                        message.qos,
                        message.retain,
                        message.properties.clone(),
                    )
                    .await;
                match publish {
                    Ok(publish) => started.push_back(publish),
                    Err(e) => return self.give_up(e),
                }
            }

            tokio::select! {
                // The oldest publish first, as its message must be
                // acknowledged first
                done = oldest(&mut started) => {
                    started.pop_front();
                    let message = pipeline.messages.pop_front().expect("one per publish");
                    match done {
                        Ok(()) => self.status.count_forwarded(outbound),
                        Err(e) if !refused(&e) => {
                            // Kept, with those after it, for the next try
                            pipeline.messages.push_front(message);
                            return self.give_up(e);
                        }
                        Err(e) => {
                            self.status.count_dropped();
                            warn!(
                                "Bridge {}: dropping `{}`, refused: {}",
                                self.name, message.topic, e
                            );
                        }
                    }
                    if let Some(token) = message.ack {
                        pipeline.acks.push_back(token);
                    }
                }
                event = from.recv(), if pipeline.messages.len() < window => {
                    let Some(event) = event else {
                        return Stop::SourceClosed;
                    };
                    match event {
                        Event::Message {
                            topic,
                            payload,
                            qos,
                            retain,
                            properties,
                            subscription_ids,
                            ack,
                            ..
                        } => {
                            let targets =
                                self.take(&topic, &payload, &subscription_ids, routes, outbound);
                            if targets.is_empty() {
                                if let Some(token) = ack {
                                    pipeline.acks.push_back(token);
                                }
                                continue;
                            }
                            let last_idx = targets.len() - 1;
                            for (idx, target) in targets.into_iter().enumerate() {
                                pipeline.messages.push_back(Message {
                                    topic: target,
                                    payload: payload.clone(),
                                    qos,
                                    retain,
                                    properties: properties.clone(),
                                    // Acknowledge the source only once every
                                    // matching route's forward succeeds
                                    ack: if idx == last_idx { ack } else { None },
                                });
                            }
                        }
                        Event::Disconnected { reason, .. } => {
                            warn!("Bridge {} disconnected: {:?}", self.name, reason);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    fn give_up(&self, error: ClientError) -> Stop {
        warn!(
            "Bridge {}: forwarding stopped, kept for the next connection: {}",
            self.name, error
        );
        Stop::DestinationFailed
    }

    /// The topics a message received on `topic` is forwarded to, or empty
    /// if it isn't forwarded: no route covers it, or it is the echo of a
    /// message forwarded to an MQTT 3.1.1 remote broker.
    fn take(
        &self,
        topic: &str,
        payload: &Bytes,
        subscription_ids: &[u32],
        routes: &[Route],
        outbound: bool,
    ) -> Vec<String> {
        let mut renamed_targets = Vec::new();
        if !subscription_ids.is_empty() {
            for &id in subscription_ids {
                let route = (id as usize).checked_sub(1).and_then(|i| routes.get(i));
                if let Some(renamed) = forwarded_topic(route, topic, outbound) {
                    if !renamed_targets.contains(&renamed) {
                        renamed_targets.push(renamed);
                    }
                }
            }
        } else {
            // MQTT 3.1.1 brokers send no subscription identifiers
            for route in routes
                .iter()
                .filter(|r| topic_matches_filter(topic, &r.filter))
            {
                if let Some(renamed) = forwarded_topic(Some(route), topic, outbound) {
                    if !renamed_targets.contains(&renamed) {
                        renamed_targets.push(renamed);
                    }
                }
            }
        }
        if renamed_targets.is_empty() {
            self.status.count_dropped();
            warn!(
                "Bridge {}: dropping `{}`, which no route covers",
                self.name, topic
            );
            return Vec::new();
        }
        if let Some(echoes) = &self.echoes {
            let mut echoes = echoes.lock().unwrap();
            if outbound {
                for renamed in &renamed_targets {
                    // Only remember digests that match an inbound route and can
                    // actually echo back from the 3.1.1 remote broker
                    if self
                        .inbound
                        .iter()
                        .any(|r| topic_matches_filter(renamed, &r.filter))
                    {
                        if echoes.len() == ECHO_WINDOW {
                            echoes.pop_front();
                        }
                        echoes.push_back(echo_digest(renamed, payload));
                    }
                }
            } else {
                let digest = echo_digest(topic, payload);
                if let Some(position) = echoes.iter().position(|d| *d == digest) {
                    // The remote broker sent back what was forwarded
                    echoes.remove(position);
                    return Vec::new();
                }
            }
        }
        renamed_targets
    }
}

/// The outcome of the oldest publish, once there is one.
async fn oldest(started: &mut VecDeque<PendingPublish>) -> mercurio_client::Result<()> {
    match started.front_mut() {
        Some(publish) => publish.await,
        None => std::future::pending().await,
    }
}

/// Whether the destination refused this message itself, so trying it
/// again can't help, rather than failed to take it.
fn refused(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::PublishRefused(_)
            | ClientError::NotSupported(_)
            | ClientError::PacketTooLarge
            | ClientError::TooLong(_)
            | ClientError::InvalidArgument(_)
    )
}

#[cfg(test)]
mod tests {
    use super::{forwarded_topic, routes, BridgeStatus, Route};
    use crate::config::Config;
    use mercurio_client::QoS;

    #[test]
    fn test_addresses_replace_host_and_port() {
        let config: Config = toml::from_str(
            r#"
            [[bridges]]
            name = "cloud"
            addresses = ["a.example.com:8883", "[2001:db8::1]:1883"]
            topics = []
            "#,
        )
        .unwrap();
        assert_eq!(
            super::addresses(&config.bridges[0]).unwrap(),
            [
                ("a.example.com".to_string(), 8883),
                ("2001:db8::1".to_string(), 1883)
            ]
        );
    }

    #[test]
    fn test_a_ca_or_client_certificate_turns_tls_on() {
        const FIXTURES: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../mercurio-server/tests/fixtures"
        );
        for tls in [
            format!("ca_path = \"{FIXTURES}/cert.pem\""),
            format!("cert_path = \"{FIXTURES}/cert.pem\"\nkey_path = \"{FIXTURES}/key.pem\""),
        ] {
            let config: Config = toml::from_str(&format!(
                "[[bridges]]\nname = \"cloud\"\nhost = \"h\"\ntopics = []\n\
                 [bridges.tls]\nenabled = false\n{tls}\n"
            ))
            .unwrap();
            let config = config.bridges.into_iter().next().unwrap();
            let (connector, _) = mercurio_server::server::LocalConnector::new();
            let bridge = super::prepare(&config, connector).unwrap();
            let options = format!("{:?}", bridge.remotes[0].1);
            assert!(options.contains("enabled: true"), "{tls}: {options}");
        }
    }

    fn prepared(extra: &str) -> super::Bridge {
        let config: Config = toml::from_str(&format!(
            "[[bridges]]\nname = \"cloud\"\nhost = \"h\"\n{extra}\n\
             [[bridges.topics]]\npattern = \"a/#\"\n"
        ))
        .unwrap();
        let config = config.bridges.into_iter().next().unwrap();
        let (connector, _) = mercurio_server::server::LocalConnector::new();
        super::prepare(&config, connector).unwrap()
    }

    #[test]
    fn test_remote_connection_follows_the_configuration() {
        let options = format!("{:?}", prepared("").remotes[0].1);
        for default in [
            "keep_alive: 60,",
            "clean_start: false,",
            "session_expiry: 86400,",
            "will: None,",
        ] {
            assert!(options.contains(default), "{default}: {options}");
        }

        let options = format!(
            "{:?}",
            prepared(
                "keepalive = 30\nclean_start = true\nsession_expiry = 600\n\
                 notification_topic = \"bridges/cloud/state\"\n\
                 notifications_local_only = false"
            )
            .remotes[0]
                .1
        );
        for set in [
            "keep_alive: 30,",
            "clean_start: true,",
            "session_expiry: 600,",
            "topic: \"bridges/cloud/state\", payload: b\"0\", qos: AtLeastOnce, retain: true",
        ] {
            assert!(options.contains(set), "{set}: {options}");
        }
        // Without notifications on the remote broker, no will there
        let options = format!(
            "{:?}",
            prepared("notifications = false\nnotifications_local_only = false").remotes[0].1
        );
        assert!(options.contains("will: None,"), "{options}");
    }

    #[test]
    fn test_messages_no_route_covers_count_as_dropped() {
        let bridge = prepared("");
        let payload = bytes::Bytes::from("x");
        assert!(bridge
            .take("b/x", &payload, &[], &bridge.outbound, true)
            .is_empty());
        assert_eq!(
            bridge.take("a/x", &payload, &[], &bridge.outbound, true),
            vec!["a/x"]
        );
        let entry = serde_json::to_value(bridge.status.entry(0)).unwrap();
        assert_eq!(entry["dropped"], 1, "{entry}");
        assert_eq!(entry["forwardedOut"], 0, "{entry}");
        assert_eq!(entry["forwardedIn"], 0, "{entry}");
    }

    #[test]
    fn test_out_only_routes_do_not_pollute_311_echoes_and_overlapping_routes_both_forward() {
        let bridge = prepared(
            r#"
            protocol_version = "mqttv311"
            [[bridges.topics]]
            pattern = "out/#"
            direction = "out"
            [[bridges.topics]]
            pattern = "both/#"
            direction = "both"
            [[bridges.topics]]
            pattern = "both/alerts/#"
            direction = "out"
            remote_prefix = "urgent/"
            "#,
        );
        let payload = bytes::Bytes::from("hello");
        // Out-only traffic must not populate echoes
        assert_eq!(
            bridge.take("out/1", &payload, &[], &bridge.outbound, true),
            vec!["out/1"]
        );
        assert!(bridge.echoes.as_ref().unwrap().lock().unwrap().is_empty());

        // Overlapping outbound routes produce both targets, and bidirectional target enters echoes
        let targets = bridge.take("both/alerts/1", &payload, &[], &bridge.outbound, true);
        assert_eq!(targets, vec!["both/alerts/1", "urgent/both/alerts/1"]);
        assert_eq!(bridge.echoes.as_ref().unwrap().lock().unwrap().len(), 1);
        // Echo from remote is suppressed
        assert!(bridge
            .take("both/alerts/1", &payload, &[], &bridge.inbound, false)
            .is_empty());
        assert!(bridge.echoes.as_ref().unwrap().lock().unwrap().is_empty());
    }

    #[test]
    fn test_inbound_topics_stay_within_their_route() {
        let route = Route {
            filter: "remote/sensors/#".into(),
            qos: QoS::AtMostOnce,
            strip: "remote/".into(),
            add: String::new(),
        };
        assert_eq!(
            forwarded_topic(Some(&route), "remote/sensors/t", false).as_deref(),
            Some("sensors/t")
        );
        // Sent under the route's subscription id, but outside its filter
        assert_eq!(forwarded_topic(Some(&route), "remote/admin", false), None);

        let unprefixed = Route {
            filter: "#".into(),
            qos: QoS::AtMostOnce,
            strip: String::new(),
            add: String::new(),
        };
        assert_eq!(
            forwarded_topic(Some(&unprefixed), "$CONTROL/dynamic-security/v1", false),
            None
        );
        // Outbound, `$` topics a route names are the remote's business
        let sys = Route {
            filter: "$SYS/#".into(),
            ..unprefixed
        };
        assert!(forwarded_topic(Some(&sys), "$SYS/x", true).is_some());
        assert!(forwarded_topic(Some(&sys), "$SYS/x", false).is_none());
    }

    #[test]
    fn test_routes_follow_direction_and_prefixes() {
        let config: Config = toml::from_str(
            r#"
            [[bridges]]
            name = "cloud"
            host = "example.com"
            [[bridges.topics]]
            pattern = "sensors/#"
            qos = 1
            local_prefix = "site/"
            remote_prefix = "plant1/"
            [[bridges.topics]]
            pattern = "commands/#"
            direction = "in"
            "#,
        )
        .unwrap();

        let (outbound, inbound) = routes(&config.bridges[0]).unwrap();
        assert_eq!(
            outbound,
            [Route {
                filter: "site/sensors/#".into(),
                qos: QoS::AtLeastOnce,
                strip: "site/".into(),
                add: "plant1/".into(),
            }]
        );
        assert_eq!(inbound[0].filter, "commands/#");
        assert_eq!(inbound.len(), 1);
        assert_eq!(
            outbound[0].rename("site/sensors/t1").as_deref(),
            Some("plant1/sensors/t1")
        );
    }

    #[test]
    fn test_status_follows_the_link() {
        let status = BridgeStatus::new("cloud", "mercurio-bridge-cloud");
        assert_eq!(status.client_id(), "mercurio-bridge-cloud");
        let entry = serde_json::to_value(status.entry(3)).unwrap();
        assert_eq!(entry["name"], "cloud");
        assert_eq!(entry["connected"], false);
        assert!(entry["remoteAddress"].is_null(), "{entry}");
        assert!(entry["disconnectedSince"].is_u64(), "{entry}");
        assert!(entry.get("connectedSince").is_none(), "{entry}");
        assert_eq!(entry["queued"], 3);

        status.set(true, Some("10.0.0.1:1883"));
        let entry = serde_json::to_value(status.entry(0)).unwrap();
        assert_eq!(entry["connected"], true);
        assert_eq!(entry["remoteAddress"], "10.0.0.1:1883");
        assert!(entry["connectedSince"].is_u64(), "{entry}");
        assert!(entry.get("disconnectedSince").is_none(), "{entry}");

        status.set(false, None);
        let entry = serde_json::to_value(status.entry(0)).unwrap();
        assert_eq!(entry["connected"], false);
        assert_eq!(entry["remoteAddress"], "10.0.0.1:1883");

        status.set(true, Some(&crate::address("2001:db8::1", 1883)));
        let entry = serde_json::to_value(status.entry(0)).unwrap();
        assert_eq!(entry["remoteAddress"], "[2001:db8::1]:1883");
    }

    mod running {
        use std::{
            collections::HashSet,
            future::Future,
            net::SocketAddr,
            sync::Arc,
            time::{Duration, Instant},
        };

        use mercurio_client::{Backoff, ConnectOptions, Event, MqttClient, QoS};
        use mercurio_server::server::{
            ListenerConfig, LocalConnector, Server, ServerConfig, Transport,
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, TcpStream},
            sync::{oneshot, watch},
            task::JoinHandle,
            time::timeout,
        };

        use super::super::{prepare, BridgeStatus};
        use crate::config::BridgeConfig;

        const STATE_TOPIC: &str = "$SYS/broker/connection/mercurio-bridge-cloud/state";

        async fn start_remote() -> SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(
                Server::builder()
                    .config(Default::default())
                    .listener(ListenerConfig::new(listener, Transport::Mqtt))
                    .run(std::future::pending::<()>()),
            );
            addr
        }

        /// This broker, reached in process, until `shutdown` completes.
        async fn start_local(shutdown: impl Future + Send + 'static) -> LocalConnector {
            let (connector, local_listener) = LocalConnector::new();
            let config = ServerConfig::default();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tokio::spawn(
                Server::builder()
                    .config(config)
                    .listener(ListenerConfig::new(listener, Transport::Mqtt))
                    .local_listener(local_listener)
                    .run(shutdown),
            );
            connector
        }

        /// Passes connections through to `target` while `up` holds, and
        /// cuts them when it stops holding.
        async fn proxy(target: SocketAddr, up: watch::Receiver<bool>) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let (mut inbound, _) = listener.accept().await.unwrap();
                    if !*up.borrow() {
                        continue;
                    }
                    let mut up = up.clone();
                    tokio::spawn(async move {
                        let mut outbound = TcpStream::connect(target).await.unwrap();
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                            _ = up.wait_for(|up| !up) => {}
                        }
                    });
                }
            });
            port
        }

        fn local_client(connector: &LocalConnector, id: &str) -> ConnectOptions {
            let connector = connector.clone();
            ConnectOptions::new("localhost", 0)
                .client_id(id)
                .connector(move || std::future::ready(connector.connect()))
        }

        /// Runs a bridge forwarding `a/#` to `port`, its local client
        /// pinging every half second and given up on after 1.5 s of silence.
        fn run_bridge(
            connector: &LocalConnector,
            port: u16,
        ) -> (Arc<BridgeStatus>, JoinHandle<()>) {
            run_bridge_with(connector, port, "")
        }

        /// `run_bridge` with `extra` configuration keys.
        fn run_bridge_with(
            connector: &LocalConnector,
            port: u16,
            extra: &str,
        ) -> (Arc<BridgeStatus>, JoinHandle<()>) {
            let config: BridgeConfig = toml::from_str(&format!(
                "name = \"cloud\"\nhost = \"127.0.0.1\"\nport = {port}\n{extra}\n\
                 [[topics]]\npattern = \"a/#\"\nqos = 1\n"
            ))
            .unwrap();
            let mut bridge = prepare(&config, connector.clone()).unwrap();
            bridge.retry = Backoff::new(Duration::from_millis(100), Duration::from_millis(400));
            bridge.local_options = bridge
                .local_options
                .keep_alive(1)
                .connect_timeout(Duration::from_secs(1));
            let status = Arc::clone(&bridge.status);
            (status, tokio::spawn(bridge.run()))
        }

        fn connected(status: &BridgeStatus) -> bool {
            status.link.lock().unwrap().connected
        }

        async fn wait_until(what: &str, condition: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !condition() {
                assert!(Instant::now() < deadline, "timed out waiting until {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn remote_watcher(remote: SocketAddr) -> MqttClient {
            let watcher =
                MqttClient::connect(ConnectOptions::new("127.0.0.1", remote.port()).client_id("w"))
                    .await
                    .unwrap();
            watcher
                .subscribe(&[("a/#", QoS::AtLeastOnce)])
                .await
                .unwrap();
            watcher
        }

        async fn next_payload(client: &MqttClient) -> String {
            loop {
                match timeout(Duration::from_secs(10), client.recv()).await {
                    Ok(Some(Event::Message { payload, .. })) => {
                        return String::from_utf8(payload.to_vec()).unwrap();
                    }
                    Ok(Some(_)) => {}
                    other => panic!("no message: {other:?}"),
                }
            }
        }

        /// The retained state of the bridge on this broker.
        async fn state(connector: &LocalConnector) -> String {
            let client = MqttClient::connect(local_client(connector, "state"))
                .await
                .unwrap();
            client
                .subscribe(&[(STATE_TOPIC, QoS::AtMostOnce)])
                .await
                .unwrap();
            let state = next_payload(&client).await;
            client.disconnect().await.unwrap();
            state
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_bridge_comes_back_after_a_long_outage_with_a_backlog() {
            let remote = start_remote().await;
            let (up, up_rx) = watch::channel(true);
            let port = proxy(remote, up_rx).await;
            let connector = start_local(std::future::pending::<()>()).await;
            let watcher = remote_watcher(remote).await;
            let (status, _bridge) = run_bridge(&connector, port);
            wait_until("connected", || connected(&status)).await;

            up.send_replace(false);
            wait_until("disconnected", || !connected(&status)).await;
            assert_eq!(state(&connector).await, "0");

            // More than the bridge's client holds, over twice its keep-alive
            let publisher = MqttClient::connect(local_client(&connector, "pub"))
                .await
                .unwrap();
            for i in 0..300 {
                publisher
                    .publish(&format!("a/{i}"), i.to_string(), QoS::AtLeastOnce)
                    .await
                    .unwrap();
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert!(!connected(&status));

            up.send_replace(true);
            wait_until("reconnected", || connected(&status)).await;
            for i in 0..300 {
                assert_eq!(next_payload(&watcher).await, i.to_string());
            }
            assert_eq!(state(&connector).await, "1");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_bridge_reconnects_when_this_broker_drops_it() {
            let remote = start_remote().await;
            let connector = start_local(std::future::pending::<()>()).await;
            let watcher = remote_watcher(remote).await;
            let (status, _bridge) = run_bridge(&connector, remote.port());
            wait_until("connected", || connected(&status)).await;

            // Takes the bridge's session over, closing its connection
            let intruder = MqttClient::connect(local_client(&connector, "mercurio-bridge-cloud"))
                .await
                .unwrap();
            assert!(matches!(
                timeout(Duration::from_secs(10), intruder.recv()).await,
                Ok(Some(Event::Disconnected { .. }))
            ));
            wait_until("reconnected", || connected(&status)).await;

            let publisher = MqttClient::connect(local_client(&connector, "pub"))
                .await
                .unwrap();
            publisher
                .publish("a/after", "after", QoS::AtLeastOnce)
                .await
                .unwrap();
            assert_eq!(next_payload(&watcher).await, "after");
            assert_eq!(state(&connector).await, "1");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_the_remote_broker_gets_the_state_and_a_will_for_it() {
            let remote = start_remote().await;
            let (up, up_rx) = watch::channel(true);
            let port = proxy(remote, up_rx).await;
            let connector = start_local(std::future::pending::<()>()).await;
            let watcher =
                MqttClient::connect(ConnectOptions::new("127.0.0.1", remote.port()).client_id("w"))
                    .await
                    .unwrap();
            watcher
                .subscribe(&[("bridges/cloud/state", QoS::AtLeastOnce)])
                .await
                .unwrap();
            let (status, _bridge) = run_bridge_with(
                &connector,
                port,
                "notification_topic = \"bridges/cloud/state\"\nnotifications_local_only = false",
            );
            wait_until("connected", || connected(&status)).await;
            assert_eq!(next_payload(&watcher).await, "1");

            // The remote broker publishes the will when the link is cut
            up.send_replace(false);
            assert_eq!(next_payload(&watcher).await, "0");
            up.send_replace(true);
            assert_eq!(next_payload(&watcher).await, "1");
            // And this broker has the state on the same topic
            let client = MqttClient::connect(local_client(&connector, "state"))
                .await
                .unwrap();
            client
                .subscribe(&[("bridges/cloud/state", QoS::AtMostOnce)])
                .await
                .unwrap();
            assert_eq!(next_payload(&client).await, "1");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_forwarded_messages_are_counted_each_way() {
            let remote = start_remote().await;
            let connector = start_local(std::future::pending::<()>()).await;
            let watcher = remote_watcher(remote).await;
            let (status, _bridge) = run_bridge_with(
                &connector,
                remote.port(),
                "[[topics]]\npattern = \"b/#\"\ndirection = \"in\"\nqos = 1",
            );
            wait_until("connected", || connected(&status)).await;
            let publisher = MqttClient::connect(local_client(&connector, "pub"))
                .await
                .unwrap();
            for i in 0..3 {
                publisher
                    .publish(&format!("a/{i}"), "x", QoS::AtLeastOnce)
                    .await
                    .unwrap();
                next_payload(&watcher).await;
            }
            watcher.publish("b/1", "y", QoS::AtLeastOnce).await.unwrap();
            let counted = |field: &str| {
                serde_json::to_value(status.entry(0)).unwrap()[field]
                    .as_u64()
                    .unwrap()
            };
            wait_until("counted", || {
                counted("forwardedOut") == 3 && counted("forwardedIn") == 1
            })
            .await;
            assert_eq!(counted("dropped"), 0);
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_bridge_stops_with_this_broker() {
            let remote = start_remote().await;
            let (stop, stopped) = oneshot::channel::<()>();
            let connector = start_local(stopped).await;
            let (status, bridge) = run_bridge(&connector, remote.port());
            wait_until("connected", || connected(&status)).await;

            stop.send(()).unwrap();
            timeout(Duration::from_secs(10), bridge)
                .await
                .expect("the bridge outlived the broker")
                .unwrap();
            assert!(!connected(&status));
        }

        /// Collects payloads from `client` until it has each of `expected`,
        /// copies allowed.
        async fn receive_all(client: &MqttClient, expected: usize) -> HashSet<usize> {
            let mut received = HashSet::new();
            while received.len() < expected {
                match timeout(Duration::from_secs(10), client.recv()).await {
                    Ok(Some(Event::Message { payload, .. })) => {
                        received.insert(
                            String::from_utf8(payload.to_vec())
                                .unwrap()
                                .parse()
                                .unwrap(),
                        );
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            received
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_messages_in_flight_when_the_remote_drops_are_forwarded_later() {
            const MESSAGES: usize = 400;
            let remote = start_remote().await;
            let (up, up_rx) = watch::channel(true);
            let port = proxy(remote, up_rx).await;
            let connector = start_local(std::future::pending::<()>()).await;
            let watcher = remote_watcher(remote).await;
            let (status, _bridge) = run_bridge(&connector, port);
            wait_until("connected", || connected(&status)).await;

            let publisher = MqttClient::connect(local_client(&connector, "pub"))
                .await
                .unwrap();
            let publishing = tokio::spawn(async move {
                for i in 0..MESSAGES {
                    publisher
                        .publish(&format!("a/{i}"), i.to_string(), QoS::AtLeastOnce)
                        .await
                        .unwrap();
                }
            });
            // Cut the link while messages flow, a few times
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                up.send_replace(false);
                wait_until("disconnected", || !connected(&status)).await;
                up.send_replace(true);
                wait_until("reconnected", || connected(&status)).await;
            }
            publishing.await.unwrap();

            let received = receive_all(&watcher, MESSAGES).await;
            let missing: Vec<usize> = (0..MESSAGES).filter(|i| !received.contains(i)).collect();
            assert!(missing.is_empty(), "lost {missing:?}");
        }

        /// Passes connections through to `target`, each chunk `delay`
        /// late, as over a long link.
        async fn slow_proxy(target: SocketAddr, delay: Duration) -> u16 {
            async fn pass(
                mut from: tokio::net::tcp::OwnedReadHalf,
                mut to: tokio::net::tcp::OwnedWriteHalf,
                delay: Duration,
            ) {
                let (tx, mut rx) =
                    tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
                tokio::spawn(async move {
                    while let Some((at, chunk)) = rx.recv().await {
                        tokio::time::sleep_until(at).await;
                        if to.write_all(&chunk).await.is_err() {
                            break;
                        }
                    }
                });
                let mut buffer = [0u8; 4096];
                while let Ok(n @ 1..) = from.read(&mut buffer).await {
                    let at = tokio::time::Instant::now() + delay;
                    if tx.send((at, buffer[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let (inbound, _) = listener.accept().await.unwrap();
                    let outbound = TcpStream::connect(target).await.unwrap();
                    let (in_read, in_write) = inbound.into_split();
                    let (out_read, out_write) = outbound.into_split();
                    tokio::spawn(pass(in_read, out_write, delay));
                    tokio::spawn(pass(out_read, in_write, delay));
                }
            });
            port
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn test_forwarding_does_not_wait_a_round_trip_per_message() {
            const MESSAGES: usize = 50;
            let remote = start_remote().await;
            // 50 ms each way: one message per round trip would take 5 s
            let port = slow_proxy(remote, Duration::from_millis(50)).await;
            let connector = start_local(std::future::pending::<()>()).await;
            let watcher = remote_watcher(remote).await;
            let (status, _bridge) = run_bridge(&connector, port);
            wait_until("connected", || connected(&status)).await;

            let publisher = MqttClient::connect(local_client(&connector, "pub"))
                .await
                .unwrap();
            let start = Instant::now();
            for i in 0..MESSAGES {
                publisher
                    .publish(&format!("a/{i}"), i.to_string(), QoS::AtLeastOnce)
                    .await
                    .unwrap();
            }
            for i in 0..MESSAGES {
                assert_eq!(next_payload(&watcher).await, i.to_string());
            }
            let elapsed = start.elapsed();
            assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
        }
    }
}
