//! What the client subscribes to: SUBSCRIBE and UNSUBSCRIBE with their checks
//! and limits, the subscriptions' place in the topic tree, and the changes to
//! store.

use std::{
    collections::VecDeque,
    sync::{atomic::Ordering, Arc},
};

use mercurio_core::{
    qos::QoS,
    reason::ReasonCode,
    topic::{parse_shared_subscription, topic_matches_filter, validate_subscribe_filter},
};
use mercurio_packets::{
    suback::{SubAckPacket, SubAckPayload},
    subscribe::RetainHandling,
    unsuback::{UnsubAckPacket, UnsubAckPayload},
    unsubscribe::UnsubscribePacket,
    ControlPacket,
};
use mercurio_storage::{RetainedMessageStore, StoredSubscription, Write};
use tracing::warn;

use super::{RetainedDelivery, Session, State};
use crate::{
    acl::Access,
    broker::Broker,
    error::Result,
    plugin::{Chain, Event},
    queue::Subscriber,
    sys::DropCause,
};

impl Session {
    /// Returns the subscriptions of this session with their granted QoS and
    /// options.
    pub(crate) async fn get_subscriptions(&self) -> Vec<StoredSubscription> {
        let session = self.shared.state.lock().await;
        session.subscriptions.values().cloned().collect()
    }

    /// Restore subscriptions by re-subscribing to the broker.
    /// Called when restoring a persisted session at startup (`chain = None`)
    /// or when resuming a persisted session on connect (`chain = Some(...)`).
    /// When `chain` is given, every filter is checked against `Access::Subscribe`;
    /// denied subscriptions are skipped, returned as `Write::RemoveSubscription`
    /// changes, and any queued messages that no longer match a remaining
    /// subscription are dropped.
    pub(crate) async fn restore_subscriptions<S: RetainedMessageStore>(
        &mut self,
        subscriptions: Vec<StoredSubscription>,
        broker: &Broker<S>,
        chain: Option<&Chain>,
    ) -> Result<Vec<Write>> {
        let check_acl = chain.filter(|c| !c.is_empty() && !c.is_trusted());
        let identity = if check_acl.is_some() {
            Some(self.identity().await)
        } else {
            None
        };

        let mut allowed = Vec::with_capacity(subscriptions.len());
        let mut removed = Vec::new();
        for subscription in subscriptions {
            // Stored by an older version that accepted it, such as one
            // deeper than the level limit
            if let Err(e) = validate_subscribe_filter(&subscription.topic_filter) {
                warn!(
                    "Dropping stored subscription of `{}` to an invalid filter: {}",
                    self.get_client_id().await,
                    e
                );
                removed.push(Write::RemoveSubscription(subscription.topic_filter));
                continue;
            }
            if let (Some(chain), Some(identity)) = (check_acl, identity.as_ref()) {
                let filter = parse_shared_subscription(&subscription.topic_filter)
                    .map_or(subscription.topic_filter.as_str(), |(_, filter)| filter);
                if !chain.may(identity, filter, Access::Subscribe).await {
                    warn!(
                        "Dropping revoked stored subscription of `{}` to `{}`",
                        identity.client_id, subscription.topic_filter
                    );
                    removed.push(Write::RemoveSubscription(subscription.topic_filter));
                    continue;
                }
            }
            allowed.push(subscription);
        }

        let remaining_filters = {
            let mut session = self.shared.state.lock().await;
            session.topics = Some(broker.topics());
            for subscription in allowed {
                // Retained messages are only sent for a new SUBSCRIBE, not when an
                // existing subscription is resumed [MQTT-3.3.1-9]
                broker.subscribe(
                    &subscription.topic_filter,
                    self.shared.subscriber_id,
                    self.subscriber(&subscription),
                );
                session
                    .subscriptions
                    .insert(subscription.topic_filter.clone(), subscription);
            }
            if removed.is_empty() {
                None
            } else {
                Some(
                    session
                        .subscriptions
                        .keys()
                        .map(|f| {
                            parse_shared_subscription(f)
                                .map_or(f.as_str(), |(_, filter)| filter)
                                .to_string()
                        })
                        .collect::<Vec<_>>(),
                )
            }
        };

        if let Some(remaining) = remaining_filters {
            self.shared.queue.retain_matching(
                |message| {
                    remaining
                        .iter()
                        .any(|filter| topic_matches_filter(&message.topic, filter))
                },
                DropCause::NotAuthorized,
            );
        }

        Ok(removed)
    }

    /// Revalidates all existing subscriptions of a resumed or re-authenticated
    /// session against `chain` (`Access::Subscribe`). Denied filters are removed
    /// from the session and topic tree, returned as `Write::RemoveSubscription`
    /// changes, and queued messages that no longer match any remaining
    /// subscription are dropped.
    pub(crate) async fn revalidate_subscriptions<S: RetainedMessageStore>(
        &self,
        broker: &Broker<S>,
        chain: &Chain,
    ) -> Vec<Write> {
        if chain.is_empty() || chain.is_trusted() {
            return Vec::new();
        }
        let identity = self.identity().await;
        let filters: Vec<String> = {
            let session = self.shared.state.lock().await;
            session.subscriptions.keys().cloned().collect()
        };
        if filters.is_empty() {
            return Vec::new();
        }

        let mut denied = Vec::new();
        for topic_filter in filters {
            let filter = parse_shared_subscription(&topic_filter)
                .map_or(topic_filter.as_str(), |(_, filter)| filter);
            if !chain.may(&identity, filter, Access::Subscribe).await {
                warn!(
                    "Revoking subscription of `{}` to `{}` on session resume/re-auth",
                    identity.client_id, topic_filter
                );
                denied.push(topic_filter);
            }
        }
        if denied.is_empty() {
            return Vec::new();
        }

        let (writes, remaining) = {
            let mut session = self.shared.state.lock().await;
            let mut writes = Vec::with_capacity(denied.len());
            for topic_filter in denied {
                if session.subscriptions.remove(&topic_filter).is_some() {
                    broker.unsubscribe(&topic_filter, self.shared.subscriber_id);
                    writes.push(Write::RemoveSubscription(topic_filter));
                }
            }
            let remaining: Vec<String> = session
                .subscriptions
                .keys()
                .map(|f| {
                    parse_shared_subscription(f)
                        .map_or(f.as_str(), |(_, filter)| filter)
                        .to_string()
                })
                .collect();
            (writes, remaining)
        };

        if !writes.is_empty() {
            self.shared.queue.retain_matching(
                |message| {
                    remaining
                        .iter()
                        .any(|filter| topic_matches_filter(&message.topic, filter))
                },
                DropCause::NotAuthorized,
            );
        }

        writes
    }

    /// Whether `topic` matches at least one active subscription of this session.
    pub(crate) async fn matches_any_subscription(&self, topic: &str) -> bool {
        let session = self.shared.state.lock().await;
        session.subscriptions.keys().any(|topic_filter| {
            let filter = parse_shared_subscription(topic_filter)
                .map_or(topic_filter.as_str(), |(_, filter)| filter);
            topic_matches_filter(topic, filter)
        })
    }

    pub(super) async fn handle_subscribe<S: RetainedMessageStore>(
        &mut self,
        packet: mercurio_packets::subscribe::SubscribePacket,
        broker: &Broker<S>,
        chain: &Chain,
    ) -> Result<Option<ControlPacket>> {
        let subscription_identifier = packet
            .properties
            .as_ref()
            .and_then(|p| p.subscription_id.as_ref())
            .map(|id| id.value());

        // A client can't opt out of its own messages on a shared subscription
        // [MQTT-3.8.3-4]
        if packet.payload.iter().any(|sub| {
            sub.subs_opt.no_local && parse_shared_subscription(&sub.topic_filter).is_some()
        }) {
            return Err(ReasonCode::ProtocolError.into());
        }

        // Access control may wait on a plugin, so it runs before the
        // session state is locked. Pre-check subscription quota so a client at
        // its limit cannot trigger thousands of ACL hook evaluations.
        let mut refused = Vec::with_capacity(packet.payload.len());
        let identity = self.identity().await;
        let (max_length, mut remaining_quota, existing_filters) = {
            let session = self.shared.state.lock().await;
            let remaining = session
                .max_subscriptions
                .map(|max| max.saturating_sub(session.subscriptions.len()));
            let existing: std::collections::HashSet<String> = if remaining.is_some() {
                session.subscriptions.keys().cloned().collect()
            } else {
                std::collections::HashSet::new()
            };
            (session.max_topic_filter_length, remaining, existing)
        };
        let mut newly_counted = std::collections::HashSet::new();
        for sub in &packet.payload {
            let reason = if sub.topic_filter.len() > max_length
                || validate_subscribe_filter(&sub.topic_filter).is_err()
            {
                Some(ReasonCode::TopicFilterInvalid)
            } else if remaining_quota.is_some()
                && !existing_filters.contains(&sub.topic_filter)
                && !newly_counted.contains(sub.topic_filter.as_str())
                && remaining_quota == Some(0)
            {
                Some(ReasonCode::QuotaExceeded)
            } else if !chain.is_empty() && !chain.is_trusted() {
                // The share group decides who gets each message, not which
                // messages flow, so only the topic filter is checked, as
                // mosquitto does
                let filter = parse_shared_subscription(&sub.topic_filter)
                    .map_or(sub.topic_filter.as_str(), |(_, filter)| filter);
                if chain.may(&identity, filter, Access::Subscribe).await {
                    None
                } else {
                    warn!(
                        "Client `{}` may not subscribe to `{}`",
                        identity.client_id, sub.topic_filter
                    );
                    Some(ReasonCode::NotAuthorized)
                }
            } else {
                None
            };
            if reason.is_none()
                && !existing_filters.contains(&sub.topic_filter)
                && newly_counted.insert(sub.topic_filter.as_str())
            {
                if let Some(ref mut rem) = remaining_quota {
                    *rem = rem.saturating_sub(1);
                }
            }
            refused.push(reason);
        }

        let mut session = self.shared.state.lock().await;
        let mut ack = SubAckPacket {
            packet_id: packet.packet_id,
            properties: None,
            payload: Vec::with_capacity(packet.payload.len()),
        };

        for (sub, refused) in packet.payload.iter().zip(refused) {
            if let Some(reason_code) = refused {
                ack.payload.push(SubAckPayload { reason_code });
                continue;
            }

            let at_limit = session
                .max_subscriptions
                .is_some_and(|max| session.subscriptions.len() >= max);
            if at_limit && !session.subscriptions.contains_key(&sub.topic_filter) {
                warn!(
                    "Client `{}` holds the most subscriptions allowed",
                    session.client_id
                );
                ack.payload.push(SubAckPayload {
                    reason_code: ReasonCode::QuotaExceeded,
                });
                continue;
            }

            let granted_qos = if sub.subs_opt.qos as u8 > session.maximum_qos as u8 {
                session.maximum_qos
            } else {
                sub.subs_opt.qos
            };
            let subscription = StoredSubscription {
                topic_filter: sub.topic_filter.clone(),
                qos: granted_qos,
                no_local: sub.subs_opt.no_local,
                retain_as_published: sub.subs_opt.retain_as_pub,
                subscription_identifier,
            };
            let subscriber = self.subscriber(&subscription);
            let existed = session.subscriptions.contains_key(&sub.topic_filter);
            broker.subscribe(
                &sub.topic_filter,
                self.shared.subscriber_id,
                subscriber.clone(),
            );
            if !chain.is_empty() {
                chain.emit(Event::Subscribed {
                    client: session.client_info(),
                    filter: sub.topic_filter.clone(),
                    qos: granted_qos,
                });
            }

            // Shared subscriptions are never sent retained messages
            let shared = parse_shared_subscription(&sub.topic_filter).is_some();
            let send_retained = !shared
                && match sub.subs_opt.retain_handling {
                    RetainHandling::SendRetained => true,
                    RetainHandling::SendRetainedIfNonExisting => !existed,
                    _ => false,
                };
            // Queued a page at a time by the connection loop. A repeated
            // subscription starts over, or else sends what the earlier one
            // was still owed with the new options.
            if send_retained {
                session.retained.retain(|d| d.filter != sub.topic_filter);
                session.retained.push_back(RetainedDelivery {
                    filter: sub.topic_filter.clone(),
                    subscriber,
                    messages: VecDeque::new(),
                    after: None,
                    done: false,
                });
                self.shared.owes_retained.store(true, Ordering::Relaxed);
            } else if let Some(owed) = session
                .retained
                .iter_mut()
                .find(|d| d.filter == sub.topic_filter)
            {
                owed.subscriber = subscriber;
            }
            ack.payload.push(SubAckPayload {
                reason_code: match granted_qos {
                    QoS::AtLeastOnce => ReasonCode::GrantedQoS1,
                    QoS::ExactlyOnce => ReasonCode::GrantedQoS2,
                    _ => ReasonCode::GrantedQoS0,
                },
            });

            session.topics = Some(broker.topics());
            session
                .changes
                .push(Write::AddSubscription(subscription.clone()));
            session
                .subscriptions
                .insert(sub.topic_filter.clone(), subscription);
        }

        Ok(Some(ControlPacket::SubAck(ack)))
    }

    pub(super) async fn handle_unsubscribe<S: RetainedMessageStore>(
        &mut self,
        packet: UnsubscribePacket,
        broker: &Broker<S>,
        chain: &Chain,
    ) -> Result<Option<ControlPacket>> {
        let mut session = self.shared.state.lock().await;
        let mut ack = UnsubAckPacket {
            packet_id: packet.packet_id,
            properties: None,
            payload: Vec::with_capacity(packet.payload.len()),
        };

        for unsub in &packet.payload {
            if validate_subscribe_filter(&unsub.topic_filter).is_err() {
                ack.payload.push(UnsubAckPayload {
                    reason_code: ReasonCode::TopicFilterInvalid,
                });
                continue;
            }

            broker.unsubscribe(&unsub.topic_filter, self.shared.subscriber_id);
            session.retained.retain(|d| d.filter != unsub.topic_filter);
            let reason_code = if session.subscriptions.remove(&unsub.topic_filter).is_some() {
                session
                    .changes
                    .push(Write::RemoveSubscription(unsub.topic_filter.clone()));
                ReasonCode::Success
            } else {
                ReasonCode::NoSubscriptionExisted
            };
            if reason_code == ReasonCode::Success && !chain.is_empty() {
                chain.emit(Event::Unsubscribed {
                    client: session.client_info(),
                    filter: unsub.topic_filter.clone(),
                });
            }

            ack.payload.push(UnsubAckPayload { reason_code });
        }

        Ok(Some(ControlPacket::UnsubAck(ack)))
    }

    fn subscriber(&self, subscription: &StoredSubscription) -> Subscriber {
        Subscriber {
            queue: Arc::clone(&self.shared.queue),
            session_id: self.shared.subscriber_id,
            granted_qos: subscription.qos,
            no_local: subscription.no_local,
            retain_as_published: subscription.retain_as_published,
            subscription_identifier: subscription.subscription_identifier,
            share: parse_shared_subscription(&subscription.topic_filter)
                .is_some()
                .then(|| Arc::from(subscription.topic_filter.as_str())),
        }
    }

    /// Removes every subscription of this session from the broker. Called
    /// when the session ends, so nothing is queued for it anymore.
    pub(crate) async fn unsubscribe_all(&self) {
        let mut session = self.shared.state.lock().await;
        session.unsubscribe_all(self.shared.subscriber_id);
    }
}

impl State {
    /// Removes every subscription of the session `subscriber_id` from the
    /// topic tree.
    pub(super) fn unsubscribe_all(&mut self, subscriber_id: u64) {
        if let Some(topics) = self.topics.take() {
            for topic_filter in self.subscriptions.keys() {
                topics.unsubscribe(topic_filter, subscriber_id);
            }
        }
        self.subscriptions.clear();
        self.retained.clear();
    }
}
