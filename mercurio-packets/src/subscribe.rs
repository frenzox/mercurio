//! SUBSCRIBE, a client's request for the messages of some topic filters,
//! with their options (section 3.8).

use core::mem;

#[cfg(not(feature = "std"))]
use alloc::{string::String, vec::Vec};

use bytes::{Buf, BufMut};

use mercurio_core::{
    codec::{Decoder, Encoder},
    error::EncodeError,
    error::Error,
    properties::*,
    protocol::ProtocolVersion,
    qos::QoS,
    reason::ReasonCode,
};

use crate::{push_user_property, set_once, Packet, PacketType};

#[derive(Clone, Default, Debug, PartialEq, Eq)]
/// MQTT 5 only.
pub struct SubscribeProperties {
    /// Number the server adds to each PUBLISH it sends for these
    /// subscriptions (section 3.8.2.1.2).
    pub subscription_id: Option<SubscriptionIdentifier>,
    pub user_property: Option<Vec<UserProperty>>,
}

impl Encoder for SubscribeProperties {
    fn encode(&self, buffer: &mut bytes::BytesMut) -> Result<(), EncodeError> {
        self.subscription_id.encode(buffer)?;
        self.user_property.encode(buffer)?;
        Ok(())
    }

    fn encoded_size(&self) -> usize {
        let mut len = 0;

        len += self.subscription_id.encoded_size();
        len += self.user_property.encoded_size();

        len
    }
}

impl Decoder for SubscribeProperties {
    fn decode<T: Buf>(buffer: &mut T) -> crate::Result<Self> {
        use Property::*;

        let mut properties = SubscribeProperties::default();

        decode_property_list(buffer, |property| match property {
            SubscriptionIdentifier(v) => set_once(&mut properties.subscription_id, v),
            UserProperty(v) => {
                push_user_property(&mut properties.user_property, v);
                Ok(())
            }
            _ => Err(ReasonCode::MalformedPacket.into()),
        })?;

        Ok(properties)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[derive(Default)]
/// Whether the server sends retained messages when the subscription is
/// made (section 3.8.3.1). MQTT 5 only. MQTT 3.x always sends them.
pub enum RetainHandling {
    #[default]
    SendRetained = 0x00,
    /// Send them only if the subscription didn't exist already.
    SendRetainedIfNonExisting = 0x01,
    DoNotSendRetained = 0x02,
}

/// The retain handling of a wire value, or the value itself when it is not
/// 0, 1 or 2.
impl TryFrom<u8> for RetainHandling {
    type Error = u8;

    fn try_from(n: u8) -> Result<Self, u8> {
        match n {
            0x00 => Ok(Self::SendRetained),
            0x01 => Ok(Self::SendRetainedIfNonExisting),
            0x02 => Ok(Self::DoNotSendRetained),
            _ => Err(n),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
/// The Subscription Options byte (section 3.8.3.1). MQTT 3.x has only
/// `qos`: decoding rejects the other fields, and encoding leaves them out.
pub struct SubscriptionOptions {
    /// Highest QoS the server uses to send messages for this subscription.
    pub qos: QoS,
    /// Don't send this client the messages it published itself. A protocol
    /// error on a shared subscription.
    pub no_local: bool,
    /// Keep the RETAIN flag of forwarded messages as the publisher set it.
    /// When false the server clears it, except on retained messages sent
    /// because of a new subscription.
    pub retain_as_pub: bool,
    pub retain_handling: RetainHandling,
}

impl Encoder for SubscriptionOptions {
    fn encode(&self, buffer: &mut bytes::BytesMut) -> Result<(), EncodeError> {
        let mut encoded: u8 = self.qos as u8;

        if self.no_local {
            encoded |= 0b0000_0100;
        }

        if self.retain_as_pub {
            encoded |= 0b0000_1000;
        }

        encoded |= (self.retain_handling as u8) << 4;

        buffer.put_u8(encoded);
        Ok(())
    }

    fn encoded_size(&self) -> usize {
        mem::size_of::<u8>()
    }
}

impl Decoder for SubscriptionOptions {
    fn decode<T: Buf>(buffer: &mut T) -> crate::Result<Self> {
        let opt = u8::decode(buffer)?;

        // Bits 6 and 7 are reserved [MQTT-3.8.3-5]
        if opt & 0b1100_0000 != 0 {
            return Err(ReasonCode::MalformedPacket.into());
        }

        let protocol_error = |_| Error::from(ReasonCode::ProtocolError);
        let qos = QoS::try_from(opt & 0b0000_0011).map_err(protocol_error)?;
        let no_local = (opt & 0b0000_0100) != 0;
        let retain_as_pub = (opt & 0b0000_1000) != 0;
        let retain_handling = RetainHandling::try_from(opt >> 4).map_err(protocol_error)?;

        Ok(SubscriptionOptions {
            qos,
            no_local,
            retain_as_pub,
            retain_handling,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribePayload {
    pub topic_filter: String,
    pub subs_opt: SubscriptionOptions,
}

impl Encoder for SubscribePayload {
    fn encode(&self, buffer: &mut bytes::BytesMut) -> Result<(), EncodeError> {
        self.topic_filter.encode(buffer)?;
        self.subs_opt.encode(buffer)?;
        Ok(())
    }

    fn encoded_size(&self) -> usize {
        let mut len = 0;

        len += self.topic_filter.encoded_size();
        len += self.subs_opt.encoded_size();

        len
    }
}

impl Decoder for SubscribePayload {
    fn decode<T: Buf>(buffer: &mut T) -> crate::Result<Self> {
        let topic_filter = String::decode(buffer)?;
        let subs_opt = SubscriptionOptions::decode(buffer)?;

        Ok(SubscribePayload {
            topic_filter,
            subs_opt,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscribePacket {
    pub packet_id: u16,
    pub properties: Option<SubscribeProperties>,
    /// At least one entry. An empty list decodes as a protocol error.
    pub payload: Vec<SubscribePayload>,
}

const PACKET_TYPE: u8 = 0x08;

impl Packet for SubscribePacket {
    fn encode(
        &self,
        buffer: &mut bytes::BytesMut,
        version: ProtocolVersion,
    ) -> Result<(), EncodeError> {
        crate::write_packet(buffer, |buffer| {
            if self.payload.is_empty() {
                return Err(EncodeError::EmptyPayload(PacketType::Subscribe));
            }
            if version.supports_properties()
                && self
                    .payload
                    .iter()
                    .any(|sub| sub.subs_opt.no_local && sub.topic_filter.starts_with("$share/"))
            {
                return Err(EncodeError::NoLocalOnSharedSubscription);
            }
            self.encode_inner(buffer, version.supports_properties())?;
            Ok(())
        })
    }

    fn encoded_size(&self, version: ProtocolVersion) -> usize {
        crate::packet_size(self.remaining_len(version.supports_properties()))
    }

    fn decode<T: Buf>(buffer: &mut T, version: ProtocolVersion) -> crate::Result<Self> {
        crate::decode_packet(buffer, PacketType::Subscribe, version, |flags, body| {
            Self::decode_body(flags, body, version.supports_properties())
        })
    }
}

impl SubscribePacket {
    fn remaining_len(&self, with_properties: bool) -> usize {
        // MQTT 3.x writes the same one byte of options per filter
        let mut len = self.packet_id.encoded_size() + self.payload.encoded_size();
        if with_properties {
            len += crate::property_list_size(&self.properties);
        }
        len
    }

    fn encode_inner(
        &self,
        buffer: &mut bytes::BytesMut,
        with_properties: bool,
    ) -> Result<(), EncodeError> {
        // Fixed header
        let mut fixed_header: u8 = PACKET_TYPE << 4;
        fixed_header |= 0b0000_0010;
        fixed_header.encode(buffer)?;

        crate::encode_length(self.remaining_len(with_properties), buffer)?;

        crate::encode_packet_id(self.packet_id, buffer)?;
        if with_properties {
            crate::encode_length(self.properties.encoded_size(), buffer)?;
            self.properties.encode(buffer)?;
            self.payload.encode(buffer)?;
        } else {
            // MQTT 3.x only has the QoS; the other option bits are reserved
            // and must be zero [MQTT-3.8.3-4]
            for sub in &self.payload {
                sub.topic_filter.encode(buffer)?;
                (sub.subs_opt.qos as u8).encode(buffer)?;
            }
        }
        Ok(())
    }

    fn decode_body<T: Buf>(_: u8, buffer: &mut T, with_properties: bool) -> crate::Result<Self> {
        let packet_id = crate::decode_packet_id(buffer)?;
        let properties = if with_properties {
            crate::present(SubscribeProperties::decode(buffer)?)
        } else {
            None
        };

        if !buffer.has_remaining() {
            return Err(ReasonCode::ProtocolError.into());
        }

        /// Maximum topic filters accepted in a single SUBSCRIBE packet to bound
        /// decode-time memory amplification before server quota checks run.
        const MAX_SUBSCRIPTIONS_PER_PACKET: usize = 4096;

        let mut payload = Vec::new();

        while buffer.has_remaining() {
            if payload.len() >= MAX_SUBSCRIPTIONS_PER_PACKET {
                return Err(ReasonCode::MalformedPacket.into());
            }
            let sub = SubscribePayload::decode(buffer)?;

            // MQTT 3.x only defines the QoS bits; the rest are reserved [MQTT-3.8.3-4]
            if !with_properties
                && sub.subs_opt
                    != (SubscriptionOptions {
                        qos: sub.subs_opt.qos,
                        ..Default::default()
                    })
            {
                return Err(ReasonCode::MalformedPacket.into());
            }

            // It is a Protocol Error to set No Local on a Shared Subscription [MQTT-3.8.3-4]
            if with_properties && sub.subs_opt.no_local && sub.topic_filter.starts_with("$share/") {
                return Err(ReasonCode::ProtocolError.into());
            }

            payload.push(sub);
        }

        Ok(SubscribePacket {
            packet_id,
            properties,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::string::ToString;

    use bytes::{Bytes, BytesMut};

    use crate::subscribe::*;

    #[test]
    fn test_v3_encoding_keeps_only_the_qos() {
        let packet = SubscribePacket {
            packet_id: 1,
            properties: None,
            payload: vec![SubscribePayload {
                topic_filter: "t".to_string(),
                subs_opt: SubscriptionOptions {
                    qos: QoS::AtLeastOnce,
                    no_local: true,
                    retain_as_pub: true,
                    retain_handling: RetainHandling::DoNotSendRetained,
                },
            }],
        };
        let mut encoded = BytesMut::new();
        packet
            .encode(&mut encoded, ProtocolVersion::V3_1_1)
            .unwrap();
        assert_eq!(
            &encoded[..],
            [0x82, 0x06, 0x00, 0x01, 0x00, 0x01, b't', 0x01]
        );
    }

    #[test]
    fn test_subscribe_packet_encode_decode() {
        let expected = vec![
            0x82, 0x1f, 0x00, 0x01, 0x0f, 0x0b, 0x20, 0x26, 0x00, 0x03, 0x6b, 0x65, 0x79, 0x00,
            0x05, 0x76, 0x61, 0x6c, 0x75, 0x65, 0x00, 0x0a, 0x74, 0x65, 0x73, 0x74, 0x5f, 0x74,
            0x6f, 0x70, 0x69, 0x63, 0x09,
        ];

        let properties = SubscribeProperties {
            user_property: vec![UserProperty::new("key".to_string(), "value".to_string())].into(),
            subscription_id: SubscriptionIdentifier::new(32),
        };

        let subs_opt = SubscriptionOptions {
            qos: QoS::AtLeastOnce,
            no_local: false,
            retain_as_pub: true,
            retain_handling: RetainHandling::SendRetained,
        };

        let packet = SubscribePacket {
            packet_id: 1,
            properties: Some(properties),
            payload: vec![SubscribePayload {
                topic_filter: "test_topic".to_string(),
                subs_opt,
            }],
        };

        let mut encoded = BytesMut::new();
        packet.encode(&mut encoded, ProtocolVersion::V5).unwrap();

        assert_eq!(encoded.to_vec(), expected);

        let mut bytes = Bytes::from(expected);

        let new_packet =
            SubscribePacket::decode(&mut bytes, ProtocolVersion::V5).expect("Unexpected error");
        assert_eq!(packet, new_packet);
    }
}
