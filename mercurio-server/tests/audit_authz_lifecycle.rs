mod common;

use std::{
    future::ready,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use mercurio_core::{
    properties::{AuthenticationData, AuthenticationMethod, SessionExpiryInterval},
    protocol::ProtocolVersion,
    qos::QoS,
    reason::ReasonCode,
};
use mercurio_packets::{
    auth::{AuthPacket, AuthProperties},
    connect::{ConnectPacket, ConnectPayload, ConnectProperties, Will},
    publish::PublishPacket,
    subscribe::{SubscribePacket, SubscribePayload, SubscriptionOptions},
    ControlPacket,
};
use mercurio_server::{
    acl::Access,
    plugin::{AuthExchange, AuthResult, BoxFuture, ClientInfo, Decision, Plugin},
    server::{ListenerConfig, LoginFailures, ServerConfig, Transport},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

struct ToggleAcl {
    allow_sub: AtomicBool,
    allow_read: AtomicBool,
    allow_write: AtomicBool,
}

impl ToggleAcl {
    fn new() -> Self {
        Self {
            allow_sub: AtomicBool::new(true),
            allow_read: AtomicBool::new(true),
            allow_write: AtomicBool::new(true),
        }
    }
}

impl Plugin for ToggleAcl {
    fn name(&self) -> &str {
        "toggle-acl"
    }

    fn authorize<'a>(
        &'a self,
        client: &'a ClientInfo,
        topic: &'a str,
        access: Access,
    ) -> BoxFuture<'a, Decision> {
        // Publisher / watcher clients are always allowed
        if client.client_id == "pub" || client.client_id == "watcher" {
            return Box::pin(ready(Decision::Allow));
        }
        let allowed = if topic.starts_with("secret") || topic.starts_with("status") {
            match access {
                Access::Subscribe => self.allow_sub.load(Ordering::SeqCst),
                Access::Read => self.allow_read.load(Ordering::SeqCst),
                Access::Write => self.allow_write.load(Ordering::SeqCst),
                _ => false,
            }
        } else {
            true
        };
        Box::pin(ready(if allowed {
            Decision::Allow
        } else {
            Decision::Deny
        }))
    }
}

/// Enhanced auth plugin whose `auth_data` names the user to authenticate as
/// (or `"fail"` to fail authentication).
struct SwitchAuth;

struct SwitchExchange;

impl AuthExchange for SwitchExchange {
    fn step<'a>(&'a mut self, data: Option<&'a Bytes>) -> BoxFuture<'a, AuthResult> {
        let name = data
            .and_then(|d| std::str::from_utf8(d).ok())
            .unwrap_or("")
            .to_string();
        Box::pin(ready(if name == "fail" {
            AuthResult::failed(ReasonCode::NotAuthorized)
        } else {
            AuthResult::Success {
                username: Some(name),
                data: None,
            }
        }))
    }
}

impl Plugin for SwitchAuth {
    fn name(&self) -> &str {
        "switch-auth"
    }

    fn begin_auth(&self, _client: &ClientInfo, method: &str) -> Option<Box<dyn AuthExchange>> {
        (method == "SWITCH").then(|| Box::new(SwitchExchange) as Box<dyn AuthExchange>)
    }
}

struct Client {
    stream: TcpStream,
    buffer: BytesMut,
}

impl Client {
    async fn send(&mut self, packet: ControlPacket) {
        let mut encoded = BytesMut::new();
        packet.encode(&mut encoded, ProtocolVersion::V5).unwrap();
        self.stream.write_all(&encoded).await.unwrap();
    }

    async fn receive(&mut self, wait: Duration) -> Option<ControlPacket> {
        loop {
            if ControlPacket::check(&self.buffer).is_ok() {
                return Some(ControlPacket::parse(&mut self.buffer, ProtocolVersion::V5).unwrap());
            }
            match timeout(wait, self.stream.read_buf(&mut self.buffer)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
                Ok(Ok(_)) => {}
            }
        }
    }

    async fn connect(
        addr: SocketAddr,
        client_id: &str,
        clean_start: bool,
        expiry: Option<u32>,
        will: Option<&str>,
    ) -> (Self, mercurio_packets::connack::ConnAckPacket) {
        let connect = ConnectPacket {
            protocol_version: ProtocolVersion::V5,
            clean_start,
            keepalive: 60,
            properties: Some(ConnectProperties {
                session_expiry_interval: expiry.map(SessionExpiryInterval::new),
                ..Default::default()
            }),
            payload: ConnectPayload {
                client_id: client_id.into(),
                will: will.map(|topic| Will {
                    properties: Some(Default::default()),
                    topic: topic.into(),
                    payload: Bytes::from_static(b"offline"),
                    ..Default::default()
                }),
                ..Default::default()
            },
        };
        let mut client = Self {
            stream: TcpStream::connect(addr).await.unwrap(),
            buffer: BytesMut::new(),
        };
        client.send(ControlPacket::Connect(connect)).await;
        let ControlPacket::ConnAck(connack) = client.receive(Duration::from_secs(2)).await.unwrap()
        else {
            panic!("Expected CONNACK");
        };
        (client, connack)
    }

    async fn connect_switch_proxied(
        addr: SocketAddr,
        source_ip: Option<&str>,
        client_id: &str,
        clean_start: bool,
        expiry: Option<u32>,
        user: &str,
    ) -> (Self, Option<mercurio_packets::connack::ConnAckPacket>) {
        let connect = ConnectPacket {
            protocol_version: ProtocolVersion::V5,
            clean_start,
            keepalive: 60,
            properties: Some(ConnectProperties {
                session_expiry_interval: expiry.map(SessionExpiryInterval::new),
                authentication_method: Some(AuthenticationMethod::new("SWITCH".into())),
                authentication_data: Some(AuthenticationData::new(Bytes::from(user.to_string()))),
                ..Default::default()
            }),
            payload: ConnectPayload {
                client_id: client_id.into(),
                ..Default::default()
            },
        };
        let mut client = Self {
            stream: TcpStream::connect(addr).await.unwrap(),
            buffer: BytesMut::new(),
        };
        if let Some(ip) = source_ip {
            client
                .stream
                .write_all(format!("PROXY TCP4 {ip} 127.0.0.1 5000 1883\r\n").as_bytes())
                .await
                .unwrap();
        }
        client.send(ControlPacket::Connect(connect)).await;
        let connack = match client.receive(Duration::from_secs(2)).await {
            Some(ControlPacket::ConnAck(ack)) => Some(ack),
            None => None,
            other => panic!("Expected CONNACK or close, got {other:?}"),
        };
        (client, connack)
    }

    async fn connect_switch(
        addr: SocketAddr,
        client_id: &str,
        clean_start: bool,
        expiry: Option<u32>,
        user: &str,
    ) -> (Self, mercurio_packets::connack::ConnAckPacket) {
        let (client, connack) =
            Self::connect_switch_proxied(addr, None, client_id, clean_start, expiry, user).await;
        (client, connack.expect("Expected CONNACK"))
    }

    async fn subscribe(&mut self, filter: &str, qos: QoS) {
        self.send(ControlPacket::Subscribe(SubscribePacket {
            packet_id: 1,
            properties: None,
            payload: vec![SubscribePayload {
                topic_filter: filter.into(),
                subs_opt: SubscriptionOptions {
                    qos,
                    ..Default::default()
                },
            }],
        }))
        .await;
        assert!(matches!(
            self.receive(Duration::from_secs(2)).await,
            Some(ControlPacket::SubAck(_))
        ));
    }

    async fn publish(&mut self, topic: &str, payload: &'static [u8], qos: QoS, packet_id: u16) {
        self.send(ControlPacket::Publish(PublishPacket {
            dup: false,
            qos_level: qos,
            retain: false,
            topic_name: topic.into(),
            packet_id: (qos != QoS::AtMostOnce).then_some(packet_id),
            properties: None,
            payload: Some(Bytes::from_static(payload)),
        }))
        .await;
        if qos == QoS::AtLeastOnce {
            assert!(matches!(
                self.receive(Duration::from_secs(2)).await,
                Some(ControlPacket::PubAck(_))
            ));
        }
    }
}

#[tokio::test]
async fn revoked_subscribe_acl_drops_resumed_subscription_and_queued_messages() {
    let acl = Arc::new(ToggleAcl::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = ServerConfig::default();
    config.plugins = vec![acl.clone()];
    tokio::spawn(common::broker(listener, config).run(std::future::pending::<()>()));

    let (mut sub, connack) = Client::connect(addr, "sub1", true, Some(60), None).await;
    assert_eq!(connack.reason_code, ReasonCode::Success);
    sub.subscribe("secret/#", QoS::AtLeastOnce).await;
    drop(sub);

    let (mut publisher, _) = Client::connect(addr, "pub", true, Some(0), None).await;
    publisher
        .publish("secret/queued", b"offline-msg", QoS::AtLeastOnce, 1)
        .await;

    // Revoke Subscribe ACL while Read remains allowed (as in dynsec defaults)
    acl.allow_sub.store(false, Ordering::SeqCst);

    let (mut resumed, connack) = Client::connect(addr, "sub1", false, Some(60), None).await;
    assert_eq!(connack.reason_code, ReasonCode::Success);
    assert!(connack.flags.session_present);

    // Offline queued message on revoked subscription must not be delivered
    assert!(resumed.receive(Duration::from_millis(200)).await.is_none());

    // New publishes on the revoked topic must not be delivered either
    publisher
        .publish("secret/live", b"live-msg", QoS::AtLeastOnce, 2)
        .await;
    assert!(resumed.receive(Duration::from_millis(200)).await.is_none());
}

#[tokio::test]
async fn revoked_acl_drops_retransmitted_inflight_publish() {
    let acl = Arc::new(ToggleAcl::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = ServerConfig::default();
    config.plugins = vec![acl.clone()];
    tokio::spawn(common::broker(listener, config).run(std::future::pending::<()>()));

    let (mut sub, _) = Client::connect(addr, "sub2", true, Some(60), None).await;
    sub.subscribe("secret/#", QoS::AtLeastOnce).await;

    let (mut publisher, _) = Client::connect(addr, "pub", true, Some(0), None).await;
    publisher
        .publish("secret/inflight", b"secret-data", QoS::AtLeastOnce, 1)
        .await;

    // Receive PUBLISH without sending PUBACK, then drop connection
    assert!(matches!(
        sub.receive(Duration::from_secs(2)).await,
        Some(ControlPacket::Publish(_))
    ));
    drop(sub);

    // Revoke Read ACL before reconnect
    acl.allow_read.store(false, Ordering::SeqCst);

    let (mut resumed, connack) = Client::connect(addr, "sub2", false, Some(60), None).await;
    assert_eq!(connack.reason_code, ReasonCode::Success);
    assert!(connack.flags.session_present);

    // In-flight PUBLISH must NOT be retransmitted after Read ACL revocation
    assert!(resumed.receive(Duration::from_millis(200)).await.is_none());
}

#[tokio::test]
async fn revoked_write_acl_blocks_will_publication() {
    let acl = Arc::new(ToggleAcl::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = ServerConfig::default();
    config.plugins = vec![acl.clone()];
    tokio::spawn(common::broker(listener, config).run(std::future::pending::<()>()));

    let (mut watcher, _) = Client::connect(addr, "watcher", true, Some(0), None).await;
    watcher.subscribe("status/#", QoS::AtMostOnce).await;

    let (client, connack) =
        Client::connect(addr, "will-client", true, Some(0), Some("status/will")).await;
    assert_eq!(connack.reason_code, ReasonCode::Success);

    // Revoke Write ACL before abnormal disconnect
    acl.allow_write.store(false, Ordering::SeqCst);
    drop(client);

    // Will must be dropped rather than published
    assert!(watcher.receive(Duration::from_millis(300)).await.is_none());
}

#[tokio::test]
async fn reauthentication_updates_session_owner() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = ServerConfig::default();
    config.plugins = vec![Arc::new(SwitchAuth)];
    tokio::spawn(common::broker(listener, config).run(std::future::pending::<()>()));

    let (mut client, connack) =
        Client::connect_switch(addr, "owner-test", true, Some(60), "alice").await;
    assert_eq!(connack.reason_code, ReasonCode::Success);

    // Re-authenticate as "bob"
    client
        .send(ControlPacket::Auth(AuthPacket {
            reason: ReasonCode::ReAuthenticate,
            properties: AuthProperties {
                auth_method: Some(AuthenticationMethod::new("SWITCH".into())),
                auth_data: Some(AuthenticationData::new(Bytes::from_static(b"bob"))),
                ..Default::default()
            },
        }))
        .await;
    let Some(ControlPacket::Auth(done)) = client.receive(Duration::from_secs(2)).await else {
        panic!("Expected AUTH Success");
    };
    assert_eq!(done.reason, ReasonCode::Success);
    drop(client);

    // Old user "alice" must NOT be allowed to resume the session
    let (_alice, alice_ack) =
        Client::connect_switch(addr, "owner-test", false, Some(60), "alice").await;
    assert_eq!(alice_ack.reason_code, ReasonCode::NotAuthorized);

    // New user "bob" MUST be allowed to resume the session
    let (_bob, bob_ack) = Client::connect_switch(addr, "owner-test", false, Some(60), "bob").await;
    assert_eq!(bob_ack.reason_code, ReasonCode::Success);
    assert!(bob_ack.flags.session_present);
}

#[tokio::test]
async fn failed_reauthentication_counts_towards_failed_logins_and_rate_limit() {
    let main = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = proxied.local_addr().unwrap();
    let main_addr = main.local_addr().unwrap();
    let mut config = ServerConfig::default();
    config.plugins = vec![Arc::new(SwitchAuth)];
    config.limits.login_failures = Some(LoginFailures::new(
        2,
        Duration::from_secs(60),
        Duration::from_secs(60),
    ));
    let mut proxied_listener = ListenerConfig::new(proxied, Transport::Mqtt);
    proxied_listener.proxy_protocol = true;
    proxied_listener.proxy_from = vec!["127.0.0.1".parse().unwrap()];
    let server = common::broker(main, config)
        .listeners(vec![proxied_listener])
        .build()
        .await
        .unwrap();
    tokio::spawn(server.run(std::future::pending::<()>()));

    // Fail re-auth twice from the same external IP -> should trigger auto-ban
    for i in 0..2 {
        let (mut client, connack) = Client::connect_switch_proxied(
            addr,
            Some("203.0.113.42"),
            &format!("reauth-{i}"),
            true,
            Some(0),
            "alice",
        )
        .await;
        assert_eq!(connack.unwrap().reason_code, ReasonCode::Success);
        client
            .send(ControlPacket::Auth(AuthPacket {
                reason: ReasonCode::ReAuthenticate,
                properties: AuthProperties {
                    auth_method: Some(AuthenticationMethod::new("SWITCH".into())),
                    auth_data: Some(AuthenticationData::new(Bytes::from_static(b"fail"))),
                    ..Default::default()
                },
            }))
            .await;
        let Some(ControlPacket::Disconnect(disc)) = client.receive(Duration::from_secs(2)).await
        else {
            panic!("Expected DISCONNECT on failed reauth");
        };
        assert_eq!(disc.reason, ReasonCode::NotAuthorized);
    }

    // Subsequent connection from that banned IP must be closed/refused
    let (_banned, ack) = Client::connect_switch_proxied(
        addr,
        Some("203.0.113.42"),
        "reauth-3",
        true,
        Some(0),
        "alice",
    )
    .await;
    assert!(
        ack.is_none()
            || ack
                .as_ref()
                .is_some_and(|a| a.reason_code == ReasonCode::Banned),
        "expected banned IP to be closed or refused, got {ack:?}"
    );

    // Rapid re-authentication on a single connection hits the rate limit
    let (mut spammer, connack) =
        Client::connect_switch(main_addr, "reauth-spam", true, Some(0), "alice").await;
    assert_eq!(connack.reason_code, ReasonCode::Success);
    for _ in 0..10 {
        spammer
            .send(ControlPacket::Auth(AuthPacket {
                reason: ReasonCode::ReAuthenticate,
                properties: AuthProperties {
                    auth_method: Some(AuthenticationMethod::new("SWITCH".into())),
                    auth_data: Some(AuthenticationData::new(Bytes::from_static(b"alice"))),
                    ..Default::default()
                },
            }))
            .await;
        let Some(ControlPacket::Auth(done)) = spammer.receive(Duration::from_secs(2)).await else {
            panic!("Expected AUTH Success");
        };
        assert_eq!(done.reason, ReasonCode::Success);
    }
    spammer
        .send(ControlPacket::Auth(AuthPacket {
            reason: ReasonCode::ReAuthenticate,
            properties: AuthProperties {
                auth_method: Some(AuthenticationMethod::new("SWITCH".into())),
                auth_data: Some(AuthenticationData::new(Bytes::from_static(b"alice"))),
                ..Default::default()
            },
        }))
        .await;
    let Some(ControlPacket::Disconnect(disc)) = spammer.receive(Duration::from_secs(2)).await
    else {
        panic!("Expected DISCONNECT on re-auth rate limit");
    };
    assert_eq!(disc.reason, ReasonCode::MessageRateTooHigh);
}
